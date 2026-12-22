//! Interrupted Agent tabs and their explicit, per-tab provider resume (#510).
//!
//! After a daemon crash, `SIGKILL`, or cold stop/start the old PTY is gone. The
//! daemon still retains each conversation lineage as an **interrupted** runtime
//! plus its exact resume source, and publishes both through `AgentInventory`.
//! This pure reducer decides which of those lineages the TUI shows as its own
//! tab, and it validates every step of one explicit resume so a stale, ambiguous,
//! or replayed answer can never attach the wrong runtime.
//!
//! Rules, mirroring the [3. TUI](../../../../document/03-tui.md) and
//! [4. IPC](../../../../document/04-ipc.md) contracts:
//!
//! * An interrupted tab is **never** presented as live and never carries a
//!   subscription, input, or resize affordance. `last_terminal` is display and
//!   ordering material only.
//! * Nothing here starts a provider. [`project`] is a pure read; only
//!   [`resume_command`], called from an explicit user action, produces a request.
//! * A lineage a live (or reserved) runtime still holds is not an interrupted
//!   tab, so a live runtime and its interrupted source converge to one tab.
//! * Root and managed-session lineages, and several histories inside one scope,
//!   are separate tabs keyed by [`AgentContinuationRef`]. Names, provider kind,
//!   and worktrees never merge two lineages.
//! * A lineage without a trustworthy exact target stays visible but
//!   unresumable, carrying only its non-sensitive reason.
//! * Display data is limited to the closed provider/reason vocabulary. Provider
//!   IDs, argv, cwd, and transcripts never enter a tab.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Utc};
use usagi_core::domain::agent::{
    AgentInventory, AgentResumableInventoryItem, AgentResumeRelation, AgentResumeTarget,
    AgentRuntimeInventoryItem, AgentRuntimeInventoryState, ProviderKind, ProviderResumePhase,
    ProviderResumeReason,
};
use usagi_core::domain::id::{
    AgentContinuationRef, DaemonGeneration, OperationId, SessionId, TerminalContinuationRef,
    TerminalId, TerminalRef, WorkspaceId,
};
use usagi_core::domain::restore_plan::{
    RestoreContinuationRef, RestoreItemKind, RestoreResumeTarget, WorkspaceRestorePlan,
};
use usagi_core::domain::terminal_launch::{
    ScreenCheckpointRef, TerminalProfileId, TerminalResumeTarget,
};
use usagi_core::infrastructure::ipc::HistorySnapshotReply;
use usagi_core::usecase::vt_screen::VtScreen;

/// One interrupted Agent conversation projected as its own tab.
///
/// The tab owns no terminal input. Explicit selection may resume it or ask to
/// remove it; [`Self::target`] is the daemon-issued opaque source and every
/// other field is closed display vocabulary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InterruptedTab {
    /// Daemon-issued, provider-neutral conversation lineage. This is the tab's
    /// stable key across reopen, refresh, and duplicate inventory rows.
    pub continuation: AgentContinuationRef,
    /// Owning managed session; absent for a workspace-root Agent.
    pub session_id: Option<SessionId>,
    /// Last known terminal incarnation of the interrupted runtime. It orders the
    /// tab and identifies the dead PTY that must never be attached again.
    pub last_terminal: TerminalRef,
    /// Provider owning the conversation, when metadata named one.
    pub provider: Option<ProviderKind>,
    /// Last durable non-sensitive phase, when one was retained.
    pub last_known_phase: Option<ProviderResumePhase>,
    /// Non-sensitive explanation of the tab's resume availability.
    pub reason: ProviderResumeReason,
    /// Exact resume source. `None` keeps the tab visible but unresumable.
    pub target: Option<AgentResumeTarget>,
}

impl InterruptedTab {
    /// Whether an explicit resume may be requested for this exact tab.
    #[must_use]
    pub const fn resumable(&self) -> bool {
        self.target.is_some()
    }

    /// A stable tab label built only from the closed provider vocabulary.
    #[must_use]
    pub fn safe_label(&self) -> String {
        format!("{} (interrupted)", provider_label(self.provider))
    }

    /// Non-sensitive detail line for the selected tab's body.
    #[must_use]
    pub const fn safe_detail(&self) -> &'static str {
        if self.target.is_some() {
            "This conversation was interrupted. Resume starts a new Agent for it."
        } else {
            reason_detail(self.reason)
        }
    }
}

/// Display name of a provider, or the neutral name when none was retained.
#[must_use]
pub const fn provider_label(provider: Option<ProviderKind>) -> &'static str {
    match provider {
        Some(ProviderKind::Claude) => "Claude",
        Some(ProviderKind::Codex) => "Codex",
        Some(ProviderKind::Agy) => "Antigravity",
        None => "Agent",
    }
}

/// Why an interrupted tab cannot be resumed, in non-sensitive display copy.
#[must_use]
pub const fn reason_detail(reason: ProviderResumeReason) -> &'static str {
    match reason {
        ProviderResumeReason::ExplicitResumeAvailable => {
            "This conversation was interrupted. Resume starts a new Agent for it."
        }
        ProviderResumeReason::LiveOrOwnershipUnknown => {
            "This conversation is still held by a running Agent; it cannot be resumed."
        }
        ProviderResumeReason::ProviderMetadataUnavailable => {
            "This conversation kept no resume metadata; it cannot be resumed."
        }
        ProviderResumeReason::AmbiguousProviderMetadata => {
            "This conversation's resume metadata is ambiguous; it cannot be resumed."
        }
        ProviderResumeReason::IncompatibleProviderMetadata => {
            "This conversation's resume metadata does not match this Agent; it cannot be resumed."
        }
        ProviderResumeReason::SourceAlreadySuperseded => {
            "This conversation was already resumed elsewhere; it cannot be resumed again."
        }
    }
}

/// The interrupted tabs of one workspace, in display order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InterruptedProjection {
    /// Deduped by lineage, ordered by the saved display intent first.
    pub tabs: Vec<InterruptedTab>,
}

/// Apply the tab visibility rules to an inactive project's Garden inventory.
/// This changes only the display copy; daemon history and live runtimes remain
/// intact. Without a resident pane registry, the same pure tab projection owns
/// dismissal, live-lineage suppression, and interrupted-lineage deduplication.
pub fn retain_visible_interrupted(
    inventory: &mut AgentInventory,
    dismissed: &BTreeSet<AgentContinuationRef>,
) {
    let allowed = inventory
        .runtimes
        .iter()
        .filter_map(|item| item.runtime.session_id)
        .collect();
    let visible = project(
        inventory,
        inventory.workspace_id,
        &allowed,
        &[],
        dismissed,
        &BTreeSet::new(),
    )
    .tabs
    .into_iter()
    .map(|tab| (tab.continuation, tab.last_terminal))
    .collect::<BTreeMap<_, _>>();
    inventory.runtimes.retain(|item| {
        item.state != AgentRuntimeInventoryState::Interrupted
            || visible.get(&item.continuation) == Some(&item.runtime.terminal)
    });
}

/// Projects `inventory` into the interrupted tabs one TUI displays.
///
/// * `workspace` fences the observation: an inventory for another workspace
///   projects nothing.
/// * `allowed_sessions` is the set of managed sessions this TUI refreshed
///   successfully. The workspace root is always in scope.
/// * `order` is the saved [`super::agent_tab_intent`] slot order, so a restored
///   tab keeps the position the user last saw it in.
/// * `dismissed` are the lineages the user closed; they stay hidden until they
///   also appear in `reopened`. Inventory absence never clears a dismissal.
///
/// The result is a pure function of its inputs, so a refreshed or duplicated
/// observation converges to the same tabs instead of adding a second one.
#[must_use]
pub fn project(
    inventory: &AgentInventory,
    workspace: WorkspaceId,
    allowed_sessions: &BTreeSet<SessionId>,
    order: &[AgentContinuationRef],
    dismissed: &BTreeSet<AgentContinuationRef>,
    reopened: &BTreeSet<AgentContinuationRef>,
) -> InterruptedProjection {
    if inventory.workspace_id != workspace {
        return InterruptedProjection::default();
    }
    let in_scope = |item: &AgentRuntimeInventoryItem| {
        item.runtime.terminal.workspace_id == workspace
            // A deserialized runtime may disagree with itself; the pane scope is
            // only trustworthy when the runtime and its terminal agree.
            && item.runtime.session_id == item.runtime.terminal.session_id
            && item
                .runtime
                .session_id
                .is_none_or(|session| allowed_sessions.contains(&session))
    };
    let held = inventory
        .runtimes
        .iter()
        .filter(|item| in_scope(item))
        .filter(|item| {
            matches!(
                item.state,
                AgentRuntimeInventoryState::Live | AgentRuntimeInventoryState::Reserved
            )
        })
        .map(|item| item.continuation)
        .collect::<BTreeSet<_>>();
    let sources = inventory
        .resumable
        .iter()
        .map(|item| (item.runtime_id, item))
        .collect::<BTreeMap<_, _>>();

    let mut candidates: BTreeMap<AgentContinuationRef, InterruptedTab> = BTreeMap::new();
    for item in inventory.runtimes.iter().filter(|item| in_scope(item)) {
        if item.state != AgentRuntimeInventoryState::Interrupted
            || held.contains(&item.continuation)
            || (dismissed.contains(&item.continuation) && !reopened.contains(&item.continuation))
        {
            continue;
        }
        let source = sources.get(&item.runtime.agent_runtime_id).copied();
        let tab = tab(item, source);
        // Two interrupted records may share one lineage after a resume that was
        // itself interrupted. Prefer a resumable row, then the greater
        // (generation, terminal ID) pair. A full tie keeps the first row.
        match candidates.get(&item.continuation) {
            Some(current) if !supersedes(&tab, current) => {}
            _ => {
                candidates.insert(item.continuation, tab);
            }
        }
    }

    let position = order
        .iter()
        .enumerate()
        .map(|(index, continuation)| (*continuation, index))
        .collect::<BTreeMap<_, _>>();
    let mut tabs = candidates.into_values().collect::<Vec<_>>();
    tabs.sort_by_key(|tab| {
        (
            // Saved slots keep their order; a lineage rediscovered from
            // inventory alone follows them deterministically.
            position
                .get(&tab.continuation)
                .copied()
                .unwrap_or(usize::MAX),
            tab.session_id,
            terminal_sort_key(&tab.last_terminal),
            tab.continuation,
        )
    });
    InterruptedProjection { tabs }
}

fn tab(
    item: &AgentRuntimeInventoryItem,
    source: Option<&AgentResumableInventoryItem>,
) -> InterruptedTab {
    let Some(source) = source else {
        return InterruptedTab {
            continuation: item.continuation,
            session_id: item.runtime.session_id,
            last_terminal: item.runtime.terminal.clone(),
            provider: None,
            last_known_phase: None,
            reason: ProviderResumeReason::ProviderMetadataUnavailable,
            target: None,
        };
    };
    InterruptedTab {
        continuation: item.continuation,
        session_id: item.runtime.session_id,
        last_terminal: item.runtime.terminal.clone(),
        provider: source.provider,
        last_known_phase: source.last_known_phase,
        reason: source.reason,
        target: trusted_target(item, source),
    }
}

/// Accepts the daemon's exact target only when it describes this very runtime.
/// Anything else is treated as absent, so an unavailable or mismatched source
/// can never seed a resume request. The source row is already keyed by this
/// runtime's ID, so only the target's own fences are re-checked here.
fn trusted_target(
    item: &AgentRuntimeInventoryItem,
    source: &AgentResumableInventoryItem,
) -> Option<AgentResumeTarget> {
    let target = source.target.as_ref()?;
    (source.available
        && source.reason == ProviderResumeReason::ExplicitResumeAvailable
        && target.continuation == item.continuation
        && target.runtime_id == item.runtime.agent_runtime_id
        && target.workspace_id == item.runtime.terminal.workspace_id
        && target.session_id == item.runtime.session_id
        && target.worktree_id == item.runtime.terminal.worktree_id)
        .then(|| target.clone())
}

fn supersedes(candidate: &InterruptedTab, current: &InterruptedTab) -> bool {
    (
        candidate.target.is_some(),
        terminal_sort_key(&candidate.last_terminal),
    ) > (
        current.target.is_some(),
        terminal_sort_key(&current.last_terminal),
    )
}

fn terminal_sort_key(terminal: &TerminalRef) -> (DaemonGeneration, TerminalId) {
    (terminal.daemon_generation, terminal.terminal_id)
}

/// One explicit resume request for exactly one interrupted tab.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResumeCommand {
    /// The daemon-issued opaque source the user selected.
    pub target: AgentResumeTarget,
    /// Durable operation identity that makes a replayed answer harmless.
    pub operation: OperationId,
}

/// The exact replacement one accepted resume produced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResumeReplacement {
    /// Lineage shared by the interrupted source and its replacement.
    pub continuation: AgentContinuationRef,
    /// New, fully fenced terminal of the replacement runtime.
    pub terminal: TerminalRef,
}

/// Why a resume request or answer was refused. Every variant is safe to show:
/// none of them carries provider metadata or a raw daemon error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResumeRejection {
    /// The tab has no trustworthy exact target.
    NotResumable,
    /// A resume for this tab is already in flight (a repeated activation).
    AlreadyResuming,
    /// The answer belongs to a different operation.
    OperationMismatch,
    /// The daemon did not return the source-to-replacement relation.
    RelationMissing,
    /// The answer names a different lineage.
    ContinuationMismatch,
    /// The answer names a different interrupted source or runtime.
    SourceMismatch,
    /// The replacement is not a new terminal in this tab's own scope.
    ReplacementNotFenced,
}

impl ResumeRejection {
    /// Secret-free feedback suitable for the pane footer.
    #[must_use]
    pub const fn safe_message(self) -> &'static str {
        match self {
            Self::NotResumable => "This conversation cannot be resumed",
            Self::AlreadyResuming => "This conversation is already being resumed",
            Self::OperationMismatch => "A stale resume answer was ignored",
            Self::RelationMissing => "The daemon did not confirm which conversation was resumed",
            Self::ContinuationMismatch | Self::SourceMismatch => {
                "The daemon answered for a different conversation; refresh and retry"
            }
            Self::ReplacementNotFenced => {
                "The daemon did not return a new Agent terminal; refresh and retry"
            }
        }
    }
}

/// Builds the request for one explicitly selected interrupted tab.
///
/// `in_flight` is the operation already resuming this tab, if any: a repeated
/// activation converges to the first operation rather than spawning a second
/// runtime.
///
/// # Errors
///
/// Returns [`ResumeRejection::NotResumable`] when the tab has no trustworthy
/// target and [`ResumeRejection::AlreadyResuming`] for a repeated activation.
pub fn resume_command(
    tab: &InterruptedTab,
    in_flight: Option<OperationId>,
    operation: OperationId,
) -> Result<ResumeCommand, ResumeRejection> {
    if in_flight.is_some() {
        return Err(ResumeRejection::AlreadyResuming);
    }
    tab.target
        .clone()
        .map(|target| ResumeCommand { target, operation })
        .ok_or(ResumeRejection::NotResumable)
}

/// Validates one resume answer before the interrupted tab becomes live.
///
/// The replacement is accepted only when the answered operation, the lineage,
/// the exact interrupted source, and a genuinely new terminal in this tab's own
/// scope all agree. Any disagreement leaves the interrupted tab in place.
///
/// # Errors
///
/// Returns the matching [`ResumeRejection`] for a stale operation, a missing
/// relation, a different lineage or source, or a replacement that is not a new
/// fully fenced terminal of this scope.
pub fn accept_replacement(
    tab: &InterruptedTab,
    in_flight: OperationId,
    answered: OperationId,
    continuation: Option<AgentContinuationRef>,
    relation: Option<&AgentResumeRelation>,
    terminal: &TerminalRef,
) -> Result<ResumeReplacement, ResumeRejection> {
    if answered != in_flight {
        return Err(ResumeRejection::OperationMismatch);
    }
    let target = tab.target.as_ref().ok_or(ResumeRejection::NotResumable)?;
    let relation = relation.ok_or(ResumeRejection::RelationMissing)?;
    if continuation != Some(tab.continuation) {
        return Err(ResumeRejection::ContinuationMismatch);
    }
    if relation.source != target.source || relation.replacement_runtime == target.runtime_id {
        return Err(ResumeRejection::SourceMismatch);
    }
    // The replacement must be one new incarnation of this exact scope. The dead
    // PTY of the interrupted runtime is never a valid answer.
    if !relation.replacement_terminal.fences(terminal)
        || terminal.fences(&tab.last_terminal)
        || terminal.workspace_id != target.workspace_id
        || terminal.session_id != target.session_id
        || terminal.worktree_id != target.worktree_id
    {
        return Err(ResumeRejection::ReplacementNotFenced);
    }
    Ok(ResumeReplacement {
        continuation: tab.continuation,
        terminal: terminal.clone(),
    })
}

/// One interrupted generic terminal lineage projected as a read-only tab
/// awaiting explicit user resume.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InterruptedTerminalTab {
    pub continuation: TerminalContinuationRef,
    pub session_id: Option<SessionId>,
    pub last_terminal: TerminalRef,
    pub profile_id: TerminalProfileId,
    pub reason: Option<String>,
    pub target: Option<TerminalResumeTarget>,
}

impl InterruptedTerminalTab {
    /// Whether an explicit replacement shell can be started for this tab.
    #[must_use]
    pub const fn resumable(&self) -> bool {
        self.target.is_some()
    }

    /// Safe label for the tab strip.
    #[must_use]
    pub fn safe_label(&self) -> String {
        "Terminal (interrupted)".to_owned()
    }

    /// Non-sensitive detail line shown when the tab is selected.
    #[must_use]
    pub fn safe_detail(&self) -> String {
        if self.target.is_some() {
            "This terminal was interrupted. Resume opens a fresh shell in the same scope."
                .to_owned()
        } else {
            self.reason
                .clone()
                .unwrap_or_else(|| "This terminal cannot be resumed.".to_owned())
        }
    }
}

/// Exact command emitted for an explicit interrupted generic terminal resume.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InterruptedTerminalResumeCommand {
    pub continuation: TerminalContinuationRef,
    pub operation: OperationId,
    pub target: TerminalResumeTarget,
}

/// Validates and builds one explicit generic terminal resume command.
///
/// # Errors
///
/// Returns [`ResumeRejection::NotResumable`] when no exact target exists or
/// [`ResumeRejection::AlreadyInFlight`] when a resume is already running.
pub fn resume_terminal_command(
    tab: &InterruptedTerminalTab,
    in_flight: Option<OperationId>,
    operation: OperationId,
) -> Result<InterruptedTerminalResumeCommand, ResumeRejection> {
    if in_flight.is_some() {
        return Err(ResumeRejection::AlreadyResuming);
    }
    let target = tab.target.clone().ok_or(ResumeRejection::NotResumable)?;
    Ok(InterruptedTerminalResumeCommand {
        continuation: tab.continuation,
        operation,
        target,
    })
}

/// Validates a daemon replacement `TerminalRef` against the interrupted
/// generic terminal tab's in-flight operation, dead terminal, and exact scope.
///
/// # Errors
///
/// Returns [`ResumeRejection::OperationMismatch`] for a stale/unmatched
/// operation, [`ResumeRejection::NotResumable`] when the tab lacks an exact
/// target, or [`ResumeRejection::ReplacementNotFenced`] when the reply echoes
/// the dead terminal or crosses workspace/session/worktree scope.
pub fn accept_terminal_replacement(
    tab: &InterruptedTerminalTab,
    in_flight: OperationId,
    answered: OperationId,
    terminal: &TerminalRef,
) -> Result<TerminalRef, ResumeRejection> {
    if answered != in_flight {
        return Err(ResumeRejection::OperationMismatch);
    }
    let target = tab.target.as_ref().ok_or(ResumeRejection::NotResumable)?;
    if terminal.fences(&tab.last_terminal)
        || terminal.workspace_id != target.workspace_id
        || terminal.session_id != target.session_id
        || terminal.worktree_id != target.worktree_id
    {
        return Err(ResumeRejection::ReplacementNotFenced);
    }
    Ok(terminal.clone())
}

/// Projects interrupted generic terminals from a daemon [`WorkspaceRestorePlan`].
///
/// # Panics
/// Cannot panic in practice: `"login-shell"` is a compile-time valid
/// [`TerminalProfileId`] fallback.
#[must_use]
pub fn project_interrupted_terminals(
    plan: &WorkspaceRestorePlan,
    workspace: WorkspaceId,
    allowed_sessions: &BTreeSet<SessionId>,
) -> Vec<InterruptedTerminalTab> {
    if plan.workspace_id != workspace {
        return Vec::new();
    }
    let mut tabs = Vec::new();
    for item in &plan.items {
        if item.kind != RestoreItemKind::Terminal
            || item.workspace_id != workspace
            || item.source_terminal.workspace_id != workspace
            || item.source_terminal.session_id != item.session_id
            || !item
                .session_id
                .is_none_or(|session| allowed_sessions.contains(&session))
        {
            continue;
        }
        let RestoreContinuationRef::Terminal(continuation) = item.continuation else {
            continue;
        };
        let target = match &item.target {
            Some(RestoreResumeTarget::Terminal(target)) if item.resumable => Some(target.clone()),
            _ => None,
        };
        let profile_id = target
            .as_ref()
            .map(|target| target.profile_id.clone())
            .or_else(|| TerminalProfileId::new(&item.label).ok())
            .unwrap_or_else(|| TerminalProfileId::new("login-shell").expect("valid fallback"));
        tabs.push(InterruptedTerminalTab {
            continuation,
            session_id: item.session_id,
            last_terminal: item.source_terminal.clone(),
            profile_id,
            reason: item.reason.clone(),
            target,
        });
    }
    tabs
}

/// Extracts committed durable screen checkpoint references from a restore plan.
#[must_use]
pub fn extract_screen_checkpoints(
    plan: &WorkspaceRestorePlan,
    workspace: WorkspaceId,
) -> BTreeMap<TerminalRef, ScreenCheckpointRef> {
    if plan.workspace_id != workspace {
        return BTreeMap::new();
    }
    plan.items
        .iter()
        .filter(|item| item.workspace_id == workspace)
        .filter_map(|item| {
            item.screen_checkpoint
                .as_ref()
                .map(|cp| (item.source_terminal.clone(), cp.clone()))
        })
        .collect()
}

/// Read-only last observed screen rendered for an interrupted tab.
///
/// Decoded strictly through [`VtScreen::from_checkpoint`] into unstyled text
/// rows so no raw escape sequence can ever reach the TUI surface.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InterruptedScreenHistory {
    pub observed_at: DateTime<Utc>,
    pub rows: Vec<String>,
}

impl InterruptedScreenHistory {
    /// Explicit non-live banner displayed above the read-only last screen.
    #[must_use]
    pub fn banner(&self) -> String {
        format!(
            "[History · last observed {} · not live]",
            self.observed_at.format("%Y-%m-%d %H:%M:%S UTC")
        )
    }
}

/// Decodes one verified [`HistorySnapshotReply`] into a read-only
/// [`InterruptedScreenHistory`].
///
/// # Errors
///
/// Returns a safe message if the semantic screen checkpoint cannot be decoded.
pub fn decode_history_screen(
    reply: &HistorySnapshotReply,
) -> Result<InterruptedScreenHistory, String> {
    let screen = VtScreen::from_checkpoint(&reply.checkpoint)
        .map_err(|_| "persisted screen checkpoint could not be decoded".to_owned())?;
    Ok(InterruptedScreenHistory {
        observed_at: reply.observed_at,
        rows: screen.cells_with_scrollback(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use usagi_core::domain::id::{
        AgentResumeSourceId, AgentRuntimeId, AgentRuntimeRef, WorktreeId,
    };

    struct Scope {
        workspace: WorkspaceId,
        session: Option<SessionId>,
        worktree: WorktreeId,
    }

    impl Scope {
        fn root(workspace: WorkspaceId) -> Self {
            Self {
                workspace,
                session: None,
                worktree: WorktreeId::new(),
            }
        }

        fn session(workspace: WorkspaceId) -> Self {
            Self {
                workspace,
                session: Some(SessionId::new()),
                worktree: WorktreeId::new(),
            }
        }

        fn terminal(&self) -> TerminalRef {
            TerminalRef {
                daemon_generation: DaemonGeneration::new(),
                terminal_id: TerminalId::new(),
                workspace_id: self.workspace,
                session_id: self.session,
                worktree_id: self.worktree,
            }
        }
    }

    /// One durable lineage with its interrupted runtime and exact source.
    struct Lineage {
        continuation: AgentContinuationRef,
        runtime_id: AgentRuntimeId,
        source: AgentResumeSourceId,
        terminal: TerminalRef,
        session: Option<SessionId>,
        provider: ProviderKind,
    }

    impl Lineage {
        fn new(scope: &Scope, provider: ProviderKind) -> Self {
            Self {
                continuation: AgentContinuationRef::new(),
                runtime_id: AgentRuntimeId::new(),
                source: AgentResumeSourceId::new(),
                terminal: scope.terminal(),
                session: scope.session,
                provider,
            }
        }

        fn runtime(&self, state: AgentRuntimeInventoryState) -> AgentRuntimeInventoryItem {
            AgentRuntimeInventoryItem {
                integration: None,
                reported_phase: None,
                operation_id: None,
                agent_id: None,
                launch_provenance: None,
                runtime: AgentRuntimeRef {
                    agent_runtime_id: self.runtime_id,
                    terminal: self.terminal.clone(),
                    session_id: self.session,
                },
                continuation: self.continuation,
                state,
                resumed_from: None,
            }
        }

        fn target(&self) -> AgentResumeTarget {
            AgentResumeTarget {
                continuation: self.continuation,
                source: self.source,
                workspace_id: self.terminal.workspace_id,
                session_id: self.session,
                worktree_id: self.terminal.worktree_id,
                runtime_id: self.runtime_id,
                adapter_revision: 3,
            }
        }

        fn available(&self) -> AgentResumableInventoryItem {
            AgentResumableInventoryItem {
                runtime_id: self.runtime_id,
                target: Some(self.target()),
                available: true,
                reason: ProviderResumeReason::ExplicitResumeAvailable,
                provider: Some(self.provider),
                last_known_phase: Some(ProviderResumePhase::Interrupted),
            }
        }

        fn unavailable(&self, reason: ProviderResumeReason) -> AgentResumableInventoryItem {
            AgentResumableInventoryItem {
                runtime_id: self.runtime_id,
                target: Some(self.target()),
                available: false,
                reason,
                provider: Some(self.provider),
                last_known_phase: None,
            }
        }

        /// A replacement runtime for this lineage in the same scope.
        fn replacement(&self) -> (AgentResumeRelation, TerminalRef) {
            let terminal = TerminalRef {
                daemon_generation: DaemonGeneration::new(),
                terminal_id: TerminalId::new(),
                workspace_id: self.terminal.workspace_id,
                session_id: self.session,
                worktree_id: self.terminal.worktree_id,
            };
            (
                AgentResumeRelation {
                    source: self.source,
                    replacement_runtime: AgentRuntimeId::new(),
                    replacement_terminal: terminal.clone(),
                },
                terminal,
            )
        }
    }

    fn inventory(
        workspace: WorkspaceId,
        runtimes: Vec<AgentRuntimeInventoryItem>,
        resumable: Vec<AgentResumableInventoryItem>,
    ) -> AgentInventory {
        AgentInventory {
            workspace_id: workspace,
            runtimes,
            resumable,
        }
    }

    fn projected(inventory: &AgentInventory, workspace: WorkspaceId) -> InterruptedProjection {
        let allowed = inventory
            .runtimes
            .iter()
            .filter_map(|item| item.runtime.session_id)
            .collect();
        project(
            inventory,
            workspace,
            &allowed,
            &[],
            &BTreeSet::new(),
            &BTreeSet::new(),
        )
    }

    #[test]
    fn garden_history_visibility_tracks_dismissal_and_reopen_without_hiding_live_agents() {
        let workspace = WorkspaceId::new();
        let scope = Scope::session(workspace);
        let closed = Lineage::new(&scope, ProviderKind::Codex);
        let other = Lineage::new(&Scope::session(workspace), ProviderKind::Claude);
        let live = Lineage::new(&scope, ProviderKind::Codex);
        let source = inventory(
            workspace,
            vec![
                closed.runtime(AgentRuntimeInventoryState::Interrupted),
                other.runtime(AgentRuntimeInventoryState::Interrupted),
                live.runtime(AgentRuntimeInventoryState::Live),
            ],
            vec![closed.available(), other.available()],
        );
        let mut displayed = source.clone();
        retain_visible_interrupted(
            &mut displayed,
            &BTreeSet::from([closed.continuation, live.continuation]),
        );
        assert_eq!(displayed.runtimes, source.runtimes[1..]);
        assert_eq!(displayed.resumable, source.resumable);

        // A new observation (including after reconnect or workspace switch)
        // reads the same dismissal, rather than reviving the daemon history.
        let mut refreshed = source.clone();
        retain_visible_interrupted(&mut refreshed, &BTreeSet::from([closed.continuation]));
        assert_eq!(refreshed, displayed);
        let mut reopened = source.clone();
        retain_visible_interrupted(&mut reopened, &BTreeSet::new());
        assert_eq!(reopened, source);

        let mut last = inventory(
            workspace,
            vec![closed.runtime(AgentRuntimeInventoryState::Interrupted)],
            vec![],
        );
        retain_visible_interrupted(&mut last, &BTreeSet::from([closed.continuation]));
        assert_eq!(
            last.runtimes,
            [] as [usagi_core::domain::agent::AgentRuntimeInventoryItem; 0]
        );
    }

    #[test]
    fn garden_history_uses_the_same_lineage_membership_as_tabs() {
        let workspace = WorkspaceId::new();
        let scope = Scope::session(workspace);
        let history = Lineage::new(&scope, ProviderKind::Codex);
        let mut duplicate = history.runtime(AgentRuntimeInventoryState::Interrupted);
        duplicate.runtime.agent_runtime_id = AgentRuntimeId::new();
        duplicate.runtime.terminal.terminal_id = TerminalId::new();
        let mut source = inventory(
            workspace,
            vec![
                history.runtime(AgentRuntimeInventoryState::Interrupted),
                duplicate,
            ],
            vec![history.available()],
        );
        retain_visible_interrupted(&mut source, &BTreeSet::new());
        assert_eq!(
            source.runtimes,
            vec![history.runtime(AgentRuntimeInventoryState::Interrupted)]
        );
        let mut live = history.runtime(AgentRuntimeInventoryState::Live);
        live.runtime.agent_runtime_id = AgentRuntimeId::new();
        live.runtime.terminal.terminal_id = TerminalId::new();
        source.runtimes.push(live.clone());
        retain_visible_interrupted(&mut source, &BTreeSet::new());
        assert_eq!(source.runtimes, vec![live]);
    }

    #[test]
    fn root_and_session_histories_become_separate_resumable_tabs() {
        let workspace = WorkspaceId::new();
        let root = Scope::root(workspace);
        let managed = Scope::session(workspace);
        let claude = Lineage::new(&root, ProviderKind::Claude);
        let codex = Lineage::new(&managed, ProviderKind::Codex);
        let inventory = inventory(
            workspace,
            vec![
                claude.runtime(AgentRuntimeInventoryState::Interrupted),
                codex.runtime(AgentRuntimeInventoryState::Interrupted),
            ],
            vec![claude.available(), codex.available()],
        );

        let projection = projected(&inventory, workspace);
        assert_eq!(projection.tabs.len(), 2);
        let labels = projection
            .tabs
            .iter()
            .map(InterruptedTab::safe_label)
            .collect::<BTreeSet<_>>();
        assert_eq!(
            labels,
            BTreeSet::from([
                "Claude (interrupted)".to_owned(),
                "Codex (interrupted)".to_owned()
            ])
        );
        assert!(projection.tabs.iter().all(InterruptedTab::resumable));
        // The workspace root is a first-class tab, not a rejected scope.
        assert!(projection.tabs.iter().any(|tab| tab.session_id.is_none()));
        assert!(projection.tabs.iter().any(|tab| tab.session_id.is_some()));
        assert_eq!(
            projection.tabs[0].last_known_phase,
            Some(ProviderResumePhase::Interrupted)
        );
    }

    #[test]
    fn two_histories_in_one_session_stay_two_tabs_and_a_refresh_adds_none() {
        let workspace = WorkspaceId::new();
        let managed = Scope::session(workspace);
        let first = Lineage::new(&managed, ProviderKind::Claude);
        let second = Lineage::new(&managed, ProviderKind::Claude);
        let inventory = inventory(
            workspace,
            vec![
                first.runtime(AgentRuntimeInventoryState::Interrupted),
                second.runtime(AgentRuntimeInventoryState::Interrupted),
                // A duplicated inventory row for the same lineage.
                first.runtime(AgentRuntimeInventoryState::Interrupted),
            ],
            vec![first.available(), second.available()],
        );

        let projection = projected(&inventory, workspace);
        assert_eq!(projection.tabs.len(), 2);
        assert_eq!(
            projection
                .tabs
                .iter()
                .map(|tab| tab.continuation)
                .collect::<BTreeSet<_>>(),
            BTreeSet::from([first.continuation, second.continuation])
        );
        // Re-projecting the same observation is idempotent.
        assert_eq!(projected(&inventory, workspace), projection);
    }

    #[test]
    fn saved_order_positions_tabs_and_rediscovered_lineages_follow_deterministically() {
        let workspace = WorkspaceId::new();
        let managed = Scope::session(workspace);
        let first = Lineage::new(&managed, ProviderKind::Claude);
        let second = Lineage::new(&managed, ProviderKind::Codex);
        let inventory = inventory(
            workspace,
            vec![
                first.runtime(AgentRuntimeInventoryState::Interrupted),
                second.runtime(AgentRuntimeInventoryState::Interrupted),
            ],
            vec![first.available(), second.available()],
        );
        let allowed = BTreeSet::from([managed.session.unwrap()]);

        let saved = project(
            &inventory,
            workspace,
            &allowed,
            &[second.continuation, first.continuation],
            &BTreeSet::new(),
            &BTreeSet::new(),
        );
        assert_eq!(
            saved
                .tabs
                .iter()
                .map(|tab| tab.continuation)
                .collect::<Vec<_>>(),
            vec![second.continuation, first.continuation]
        );

        // A lineage the saved intent does not know follows the saved ones, and
        // the order stays stable across observations.
        let partial = project(
            &inventory,
            workspace,
            &allowed,
            &[second.continuation],
            &BTreeSet::new(),
            &BTreeSet::new(),
        );
        assert_eq!(partial.tabs[0].continuation, second.continuation);
        assert_eq!(partial.tabs[1].continuation, first.continuation);
        assert_eq!(partial, {
            let mut reversed = inventory;
            reversed.runtimes.reverse();
            project(
                &reversed,
                workspace,
                &allowed,
                &[second.continuation],
                &BTreeSet::new(),
                &BTreeSet::new(),
            )
        });
    }

    #[test]
    fn a_live_or_reserved_lineage_is_not_an_interrupted_tab() {
        let workspace = WorkspaceId::new();
        let managed = Scope::session(workspace);
        let lineage = Lineage::new(&managed, ProviderKind::Claude);
        let replacement = AgentRuntimeInventoryItem {
            integration: None,
            reported_phase: None,
            operation_id: None,
            agent_id: None,
            launch_provenance: None,
            runtime: AgentRuntimeRef {
                agent_runtime_id: AgentRuntimeId::new(),
                terminal: managed.terminal(),
                session_id: managed.session,
            },
            continuation: lineage.continuation,
            state: AgentRuntimeInventoryState::Live,
            resumed_from: Some(lineage.source),
        };
        let live = inventory(
            workspace,
            vec![
                lineage.runtime(AgentRuntimeInventoryState::Interrupted),
                replacement,
            ],
            vec![lineage.available()],
        );
        // The live runtime and its interrupted source converge to one live tab.
        assert_eq!(projected(&live, workspace).tabs, [] as [InterruptedTab; 0]);

        let mut reserved = live;
        reserved.runtimes[1].state = AgentRuntimeInventoryState::Reserved;
        assert_eq!(
            projected(&reserved, workspace).tabs,
            [] as [InterruptedTab; 0]
        );
    }

    #[test]
    fn exited_reclaimed_and_out_of_scope_runtimes_are_not_interrupted_tabs() {
        let workspace = WorkspaceId::new();
        let managed = Scope::session(workspace);
        let exited = Lineage::new(&managed, ProviderKind::Claude);
        let reclaimed = Lineage::new(&managed, ProviderKind::Codex);
        let inventory = inventory(
            workspace,
            vec![
                exited.runtime(AgentRuntimeInventoryState::Exited),
                reclaimed.runtime(AgentRuntimeInventoryState::Reclaimed),
            ],
            vec![exited.available(), reclaimed.available()],
        );
        // Completed history is owned by the read-only completed-tab projection.
        assert_eq!(
            projected(&inventory, workspace).tabs,
            [] as [InterruptedTab; 0]
        );

        // A session this TUI did not refresh is out of scope.
        let interrupted = self::inventory(
            workspace,
            vec![exited.runtime(AgentRuntimeInventoryState::Interrupted)],
            vec![exited.available()],
        );
        assert_eq!(
            project(
                &interrupted,
                workspace,
                &BTreeSet::new(),
                &[],
                &BTreeSet::new(),
                &BTreeSet::new(),
            )
            .tabs,
            [] as [InterruptedTab; 0]
        );
        // So is an inventory for another workspace.
        assert_eq!(
            projected(&interrupted, WorkspaceId::new()).tabs,
            [] as [InterruptedTab; 0]
        );
    }

    #[test]
    fn a_runtime_disagreeing_with_its_own_terminal_scope_is_rejected() {
        let workspace = WorkspaceId::new();
        let managed = Scope::session(workspace);
        let lineage = Lineage::new(&managed, ProviderKind::Claude);
        let mut item = lineage.runtime(AgentRuntimeInventoryState::Interrupted);
        item.runtime.session_id = None;
        let inventory = inventory(workspace, vec![item], vec![lineage.available()]);
        assert_eq!(
            project(
                &inventory,
                workspace,
                &BTreeSet::from([managed.session.unwrap()]),
                &[],
                &BTreeSet::new(),
                &BTreeSet::new(),
            )
            .tabs,
            [] as [InterruptedTab; 0]
        );
    }

    #[test]
    fn a_dismissed_lineage_stays_hidden_until_an_explicit_reopen() {
        let workspace = WorkspaceId::new();
        let root = Scope::root(workspace);
        let lineage = Lineage::new(&root, ProviderKind::Codex);
        let inventory = inventory(
            workspace,
            vec![lineage.runtime(AgentRuntimeInventoryState::Interrupted)],
            vec![lineage.available()],
        );
        let dismissed = BTreeSet::from([lineage.continuation]);

        assert_eq!(
            project(
                &inventory,
                workspace,
                &BTreeSet::new(),
                &[],
                &dismissed,
                &BTreeSet::new(),
            )
            .tabs,
            [] as [InterruptedTab; 0]
        );
        let reopened = project(
            &inventory,
            workspace,
            &BTreeSet::new(),
            &[],
            &dismissed,
            &BTreeSet::from([lineage.continuation]),
        );
        assert_eq!(reopened.tabs.len(), 1);
        assert!(reopened.tabs[0].resumable());
    }

    #[test]
    fn unavailable_and_untrustworthy_sources_stay_visible_but_unresumable() {
        let workspace = WorkspaceId::new();
        let root = Scope::root(workspace);
        let missing = Lineage::new(&root, ProviderKind::Codex);
        let unavailable = Lineage::new(&root, ProviderKind::Codex);
        let inventory = inventory(
            workspace,
            vec![
                missing.runtime(AgentRuntimeInventoryState::Interrupted),
                unavailable.runtime(AgentRuntimeInventoryState::Interrupted),
            ],
            // `missing` has no source row at all: an unavailable Codex capture.
            vec![unavailable.unavailable(ProviderResumeReason::ProviderMetadataUnavailable)],
        );

        let projection = projected(&inventory, workspace);
        assert_eq!(projection.tabs.len(), 2);
        assert!(projection.tabs.iter().all(|tab| !tab.resumable()));
        assert!(
            projection
                .tabs
                .iter()
                .all(|tab| tab.reason == ProviderResumeReason::ProviderMetadataUnavailable)
        );
        assert!(
            projection
                .tabs
                .iter()
                .all(|tab| tab.safe_detail().contains("kept no resume metadata"))
        );
        // A tab without provider metadata still gets a neutral, safe label.
        assert_eq!(
            projection
                .tabs
                .iter()
                .find(|tab| tab.continuation == missing.continuation)
                .map(InterruptedTab::safe_label),
            Some("Agent (interrupted)".to_owned())
        );
    }

    /// One untrustworthy shape of a resumable inventory row.
    type SourceMutation = Box<dyn Fn(&mut AgentResumableInventoryItem)>;

    #[test]
    fn a_target_that_does_not_describe_its_own_runtime_is_dropped() {
        let workspace = WorkspaceId::new();
        let root = Scope::root(workspace);
        let lineage = Lineage::new(&root, ProviderKind::Claude);
        let other = Lineage::new(&Scope::session(workspace), ProviderKind::Claude);
        let mutations: Vec<SourceMutation> = vec![
            // Wrong lineage, runtime, scope, and availability all fail closed.
            Box::new(|item| {
                item.target.as_mut().unwrap().continuation = AgentContinuationRef::new();
            }),
            Box::new(|item| {
                item.target.as_mut().unwrap().runtime_id = AgentRuntimeId::new();
            }),
            Box::new(|item| {
                item.target.as_mut().unwrap().workspace_id = WorkspaceId::new();
            }),
            Box::new(|item| {
                item.target.as_mut().unwrap().session_id = Some(SessionId::new());
            }),
            Box::new(|item| {
                item.target.as_mut().unwrap().worktree_id = WorktreeId::new();
            }),
            Box::new(|item| item.available = false),
            Box::new(|item| item.reason = ProviderResumeReason::LiveOrOwnershipUnknown),
            Box::new(|item| item.target = None),
            Box::new(|item| item.runtime_id = AgentRuntimeId::new()),
        ];
        for mutate in mutations {
            let mut source = lineage.available();
            mutate(&mut source);
            let inventory = inventory(
                workspace,
                vec![lineage.runtime(AgentRuntimeInventoryState::Interrupted)],
                vec![source],
            );
            let projection = projected(&inventory, workspace);
            assert_eq!(projection.tabs.len(), 1);
            assert!(!projection.tabs[0].resumable());
        }
        // An unrelated lineage's source row never seeds this tab either.
        let inventory = inventory(
            workspace,
            vec![lineage.runtime(AgentRuntimeInventoryState::Interrupted)],
            vec![other.available()],
        );
        assert!(!projected(&inventory, workspace).tabs[0].resumable());
    }

    #[test]
    fn interrupted_terminal_ties_ignore_worktree_for_both_tab_order_and_replacement() {
        const LOW: &str = "9fffffff-ffff-4fff-bfff-ffffffffffff";
        const HIGH: &str = "a0000000-0000-4000-8000-000000000000";
        let workspace = WorkspaceId::new();
        let root = Scope::root(workspace);
        let mut first = Lineage::new(&root, ProviderKind::Claude);
        first.continuation = AgentContinuationRef::parse(LOW).unwrap();
        first.terminal.worktree_id = WorktreeId::parse(HIGH).unwrap();
        let mut second = Lineage::new(&root, ProviderKind::Claude);
        second.continuation = AgentContinuationRef::parse(HIGH).unwrap();
        second.terminal = TerminalRef {
            worktree_id: WorktreeId::parse(LOW).unwrap(),
            ..first.terminal.clone()
        };
        // Equal generation and terminal ID keep the first row of one lineage.
        // Between lineages the continuation breaks the tie, even across worktrees.
        let mut tied = second.runtime(AgentRuntimeInventoryState::Interrupted);
        tied.runtime.terminal = first.terminal.clone();
        let inventory = inventory(
            workspace,
            vec![
                second.runtime(AgentRuntimeInventoryState::Interrupted),
                tied,
                first.runtime(AgentRuntimeInventoryState::Interrupted),
            ],
            Vec::new(),
        );
        let tabs = projected(&inventory, workspace).tabs;
        assert_eq!(tabs.len(), 2);
        assert_eq!(tabs[0].continuation, first.continuation);
        assert_eq!(tabs[1].last_terminal, second.terminal);
    }

    #[test]
    fn a_lineage_with_two_interrupted_records_keeps_the_resumable_one() {
        let workspace = WorkspaceId::new();
        let root = Scope::root(workspace);
        let source = Lineage::new(&root, ProviderKind::Claude);
        let mut retry = Lineage::new(&root, ProviderKind::Claude);
        retry.continuation = source.continuation;
        let inventory = inventory(
            workspace,
            vec![
                source.runtime(AgentRuntimeInventoryState::Interrupted),
                retry.runtime(AgentRuntimeInventoryState::Interrupted),
            ],
            // The older record was superseded; only the retry may be resumed.
            vec![
                source.unavailable(ProviderResumeReason::SourceAlreadySuperseded),
                retry.available(),
            ],
        );

        let projection = projected(&inventory, workspace);
        assert_eq!(projection.tabs.len(), 1);
        assert!(projection.tabs[0].resumable());
        assert_eq!(
            projection.tabs[0]
                .target
                .as_ref()
                .map(|target| target.source),
            Some(retry.source)
        );
    }

    #[test]
    fn resume_is_requested_only_by_an_explicit_action_and_only_once() {
        let workspace = WorkspaceId::new();
        let root = Scope::root(workspace);
        let lineage = Lineage::new(&root, ProviderKind::Claude);
        let inventory = inventory(
            workspace,
            vec![lineage.runtime(AgentRuntimeInventoryState::Interrupted)],
            vec![lineage.available()],
        );
        let tab = projected(&inventory, workspace).tabs.remove(0);

        let operation = OperationId::new();
        let command = resume_command(&tab, None, operation).unwrap();
        assert_eq!(command.target, lineage.target());
        assert_eq!(command.operation, operation);
        // A repeated activation converges on the operation already in flight.
        assert_eq!(
            resume_command(&tab, Some(operation), OperationId::new()),
            Err(ResumeRejection::AlreadyResuming)
        );

        let unresumable = InterruptedTab {
            target: None,
            ..tab
        };
        assert_eq!(
            resume_command(&unresumable, None, OperationId::new()),
            Err(ResumeRejection::NotResumable)
        );
    }

    #[test]
    fn one_confirmed_replacement_replaces_exactly_the_resumed_tab() {
        let workspace = WorkspaceId::new();
        let managed = Scope::session(workspace);
        let lineage = Lineage::new(&managed, ProviderKind::Codex);
        let inventory = inventory(
            workspace,
            vec![lineage.runtime(AgentRuntimeInventoryState::Interrupted)],
            vec![lineage.available()],
        );
        let tab = projected(&inventory, workspace).tabs.remove(0);
        let operation = OperationId::new();
        let (relation, terminal) = lineage.replacement();

        let replacement = accept_replacement(
            &tab,
            operation,
            operation,
            Some(lineage.continuation),
            Some(&relation),
            &terminal,
        )
        .unwrap();
        assert_eq!(replacement.continuation, lineage.continuation);
        assert!(replacement.terminal.fences(&terminal));
        // The dead PTY is never the answer.
        assert!(!replacement.terminal.fences(&lineage.terminal));
    }

    #[test]
    fn a_stale_mismatched_or_unconfirmed_answer_keeps_the_interrupted_tab() {
        let workspace = WorkspaceId::new();
        let managed = Scope::session(workspace);
        let lineage = Lineage::new(&managed, ProviderKind::Codex);
        let inventory = inventory(
            workspace,
            vec![lineage.runtime(AgentRuntimeInventoryState::Interrupted)],
            vec![lineage.available()],
        );
        let tab = projected(&inventory, workspace).tabs.remove(0);
        let operation = OperationId::new();
        let (relation, terminal) = lineage.replacement();
        let accept = |continuation, relation: Option<&AgentResumeRelation>, terminal| {
            accept_replacement(&tab, operation, operation, continuation, relation, terminal)
        };

        // A late answer for another operation.
        assert_eq!(
            accept_replacement(
                &tab,
                operation,
                OperationId::new(),
                Some(lineage.continuation),
                Some(&relation),
                &terminal,
            ),
            Err(ResumeRejection::OperationMismatch)
        );
        // An ordinary launch reply carries no relation.
        assert_eq!(
            accept(Some(lineage.continuation), None, &terminal),
            Err(ResumeRejection::RelationMissing)
        );
        // A different (or absent) lineage.
        assert_eq!(
            accept(
                Some(AgentContinuationRef::new()),
                Some(&relation),
                &terminal
            ),
            Err(ResumeRejection::ContinuationMismatch)
        );
        assert_eq!(
            accept(None, Some(&relation), &terminal),
            Err(ResumeRejection::ContinuationMismatch)
        );
        // A different interrupted source, or a replacement that reuses the
        // interrupted runtime instead of creating a new one.
        let mut foreign = relation.clone();
        foreign.source = AgentResumeSourceId::new();
        assert_eq!(
            accept(Some(lineage.continuation), Some(&foreign), &terminal),
            Err(ResumeRejection::SourceMismatch)
        );
        let mut reused = relation.clone();
        reused.replacement_runtime = lineage.runtime_id;
        assert_eq!(
            accept(Some(lineage.continuation), Some(&reused), &terminal),
            Err(ResumeRejection::SourceMismatch)
        );
        // The relation and the returned terminal must be the same exact ref.
        let unrelated = managed.terminal();
        assert_eq!(
            accept(Some(lineage.continuation), Some(&relation), &unrelated),
            Err(ResumeRejection::ReplacementNotFenced)
        );
        // Re-announcing the dead PTY, or a replacement in another scope.
        let mut old_pty = relation.clone();
        old_pty.replacement_terminal = lineage.terminal.clone();
        assert_eq!(
            accept(
                Some(lineage.continuation),
                Some(&old_pty),
                &lineage.terminal
            ),
            Err(ResumeRejection::ReplacementNotFenced)
        );
        let mut foreign_scope = relation;
        foreign_scope.replacement_terminal.worktree_id = WorktreeId::new();
        assert_eq!(
            accept(
                Some(lineage.continuation),
                Some(&foreign_scope),
                &foreign_scope.replacement_terminal.clone()
            ),
            Err(ResumeRejection::ReplacementNotFenced)
        );
    }

    #[test]
    fn an_answer_for_a_tab_without_a_target_is_refused() {
        let workspace = WorkspaceId::new();
        let root = Scope::root(workspace);
        let lineage = Lineage::new(&root, ProviderKind::Claude);
        let inventory = inventory(
            workspace,
            vec![lineage.runtime(AgentRuntimeInventoryState::Interrupted)],
            vec![lineage.unavailable(ProviderResumeReason::ProviderMetadataUnavailable)],
        );
        let tab = projected(&inventory, workspace).tabs.remove(0);
        let operation = OperationId::new();
        let (relation, terminal) = lineage.replacement();
        assert_eq!(
            accept_replacement(
                &tab,
                operation,
                operation,
                Some(lineage.continuation),
                Some(&relation),
                &terminal,
            ),
            Err(ResumeRejection::NotResumable)
        );
    }

    #[test]
    fn every_display_string_is_closed_vocabulary_and_carries_no_provider_metadata() {
        let reasons = [
            ProviderResumeReason::ExplicitResumeAvailable,
            ProviderResumeReason::LiveOrOwnershipUnknown,
            ProviderResumeReason::ProviderMetadataUnavailable,
            ProviderResumeReason::AmbiguousProviderMetadata,
            ProviderResumeReason::IncompatibleProviderMetadata,
            ProviderResumeReason::SourceAlreadySuperseded,
        ];
        assert!(
            reasons
                .iter()
                .all(|reason| !reason_detail(*reason).is_empty())
        );
        assert_eq!(provider_label(Some(ProviderKind::Claude)), "Claude");
        assert_eq!(provider_label(Some(ProviderKind::Codex)), "Codex");
        assert_eq!(provider_label(Some(ProviderKind::Agy)), "Antigravity");
        assert_eq!(provider_label(None), "Agent");

        let workspace = WorkspaceId::new();
        let root = Scope::root(workspace);
        let lineage = Lineage::new(&root, ProviderKind::Claude);
        let inventory = inventory(
            workspace,
            vec![lineage.runtime(AgentRuntimeInventoryState::Interrupted)],
            vec![lineage.available()],
        );
        let tab = projected(&inventory, workspace).tabs.remove(0);
        assert!(tab.safe_detail().contains("Resume starts a new Agent"));

        let rejections = [
            ResumeRejection::NotResumable,
            ResumeRejection::AlreadyResuming,
            ResumeRejection::OperationMismatch,
            ResumeRejection::RelationMissing,
            ResumeRejection::ContinuationMismatch,
            ResumeRejection::SourceMismatch,
            ResumeRejection::ReplacementNotFenced,
        ];
        assert!(
            rejections
                .iter()
                .all(|rejection| !rejection.safe_message().is_empty())
        );
        // The derives used by the pane owner stay exercised without leaking any
        // provider-native value into a rendered string.
        let debug = format!("{tab:?} {:?}", InterruptedProjection::default());
        assert_ne!(debug, "");
        assert_eq!(tab.clone(), tab);
        assert_eq!(
            InterruptedProjection::default(),
            InterruptedProjection::default()
        );
        let command = resume_command(&tab, None, OperationId::new()).unwrap();
        assert_eq!(command.clone(), command);
        assert_ne!(format!("{command:?}"), "");
        let (relation, terminal) = lineage.replacement();
        let replacement = accept_replacement(
            &tab,
            command.operation,
            command.operation,
            Some(lineage.continuation),
            Some(&relation),
            &terminal,
        )
        .unwrap();
        assert_eq!(replacement.clone(), replacement);
        assert_ne!(format!("{replacement:?}"), "");
    }

    // Single fixture covers terminal projection filtering, resume command fencing, checkpoint extraction, and VT history decoding together.
    #[allow(clippy::too_many_lines)]
    #[test]
    fn interrupted_terminal_projection_resume_command_and_history_screen_decoding() {
        use chrono::{TimeZone, Utc};
        use usagi_core::domain::id::{
            DaemonGeneration, TerminalContinuationRef, TerminalId, TerminalRef,
            TerminalResumeSourceId, WorkspaceId, WorktreeId,
        };
        use usagi_core::domain::restore_plan::{
            RestoreContinuationRef, RestoreItemKind, RestorePlanItem, RestoreResumeTarget,
            WorkspaceRestorePlan,
        };
        use usagi_core::domain::terminal_launch::{
            ScreenCheckpointRef, TerminalProfileId, TerminalResumeTarget,
        };
        use usagi_core::infrastructure::ipc::HistorySnapshotReply;
        use usagi_core::usecase::vt_screen::VtScreen;

        use super::{
            InterruptedScreenHistory, ResumeRejection, decode_history_screen,
            extract_screen_checkpoints, project_interrupted_terminals, resume_terminal_command,
        };

        let ws = WorkspaceId::new();
        let sess = SessionId::new();
        let wt = WorktreeId::new();
        let cont_ok = TerminalContinuationRef::new();
        let cont_unresumable = TerminalContinuationRef::new();
        let cont_agent = AgentContinuationRef::new();
        let term_ok = TerminalRef {
            daemon_generation: DaemonGeneration::new(),
            terminal_id: TerminalId::new(),
            workspace_id: ws,
            session_id: Some(sess),
            worktree_id: wt,
        };
        let term_unresumable = TerminalRef {
            daemon_generation: DaemonGeneration::new(),
            terminal_id: TerminalId::new(),
            workspace_id: ws,
            session_id: None,
            worktree_id: wt,
        };
        let term_agent = TerminalRef {
            daemon_generation: DaemonGeneration::new(),
            terminal_id: TerminalId::new(),
            workspace_id: ws,
            session_id: Some(sess),
            worktree_id: wt,
        };
        let cp_ref = ScreenCheckpointRef::new("f".repeat(64), 7, Utc::now()).unwrap();
        let resume_target = TerminalResumeTarget {
            workspace_id: ws,
            session_id: Some(sess),
            worktree_id: wt,
            profile_id: TerminalProfileId::new("login-shell").unwrap(),
            profile_revision: 1,
            continuation: cont_ok,
            source_id: TerminalResumeSourceId::new(),
            source_terminal: term_ok.clone(),
        };
        let plan = WorkspaceRestorePlan {
            workspace_id: ws,
            items: vec![
                RestorePlanItem {
                    kind: RestoreItemKind::Terminal,
                    workspace_id: ws,
                    session_id: Some(sess),
                    continuation: RestoreContinuationRef::Terminal(cont_ok),
                    source_terminal: term_ok.clone(),
                    label: "login-shell".to_owned(),
                    resumable: true,
                    reason: None,
                    target: Some(RestoreResumeTarget::Terminal(resume_target.clone())),
                    screen_checkpoint: Some(cp_ref.clone()),
                },
                RestorePlanItem {
                    kind: RestoreItemKind::Terminal,
                    workspace_id: ws,
                    session_id: None,
                    continuation: RestoreContinuationRef::Terminal(cont_unresumable),
                    source_terminal: term_unresumable.clone(),
                    label: "custom-shell".to_owned(),
                    resumable: false,
                    reason: Some("missing metadata".to_owned()),
                    target: None,
                    screen_checkpoint: None,
                },
                // Agent item and dropped session item are skipped by project_interrupted_terminals.
                RestorePlanItem {
                    kind: RestoreItemKind::Agent,
                    workspace_id: ws,
                    session_id: Some(sess),
                    continuation: RestoreContinuationRef::Agent(cont_agent),
                    source_terminal: term_agent.clone(),
                    label: "codex".to_owned(),
                    resumable: false,
                    reason: None,
                    target: None,
                    screen_checkpoint: Some(cp_ref.clone()),
                },
                RestorePlanItem {
                    kind: RestoreItemKind::Terminal,
                    workspace_id: ws,
                    session_id: None,
                    continuation: RestoreContinuationRef::Agent(AgentContinuationRef::new()),
                    source_terminal: TerminalRef {
                        daemon_generation: DaemonGeneration::new(),
                        terminal_id: TerminalId::new(),
                        workspace_id: ws,
                        session_id: None,
                        worktree_id: wt,
                    },
                    label: "mismatched-kind".to_owned(),
                    resumable: false,
                    reason: None,
                    target: None,
                    screen_checkpoint: None,
                },
                RestorePlanItem {
                    kind: RestoreItemKind::Terminal,
                    workspace_id: ws,
                    session_id: None,
                    continuation: RestoreContinuationRef::Terminal(TerminalContinuationRef::new()),
                    source_terminal: TerminalRef {
                        daemon_generation: DaemonGeneration::new(),
                        terminal_id: TerminalId::new(),
                        workspace_id: ws,
                        session_id: None,
                        worktree_id: wt,
                    },
                    label: "INVALID PROFILE LABEL!".to_owned(),
                    resumable: false,
                    reason: None,
                    target: None,
                    screen_checkpoint: None,
                },
                RestorePlanItem {
                    kind: RestoreItemKind::Terminal,
                    workspace_id: ws,
                    session_id: Some(SessionId::new()),
                    continuation: RestoreContinuationRef::Terminal(TerminalContinuationRef::new()),
                    source_terminal: TerminalRef {
                        daemon_generation: DaemonGeneration::new(),
                        terminal_id: TerminalId::new(),
                        workspace_id: ws,
                        session_id: Some(SessionId::new()),
                        worktree_id: wt,
                    },
                    label: "dropped".to_owned(),
                    resumable: false,
                    reason: None,
                    target: None,
                    screen_checkpoint: None,
                },
            ],
        };

        let allowed = BTreeSet::from([sess]);
        assert_eq!(
            project_interrupted_terminals(&plan, WorkspaceId::new(), &allowed),
            []
        );
        let projected = project_interrupted_terminals(&plan, ws, &allowed);
        assert_eq!(projected.len(), 3);

        let ok_tab = projected
            .iter()
            .find(|t| t.continuation == cont_ok)
            .unwrap();
        assert!(ok_tab.resumable());
        assert_eq!(ok_tab.safe_label(), "Terminal (interrupted)");
        assert_ne!(ok_tab.safe_detail(), "");

        let no_tab = projected
            .iter()
            .find(|t| t.continuation == cont_unresumable)
            .unwrap();
        assert!(!no_tab.resumable());
        assert_eq!(no_tab.safe_detail(), "missing metadata");
        let mut no_reason = no_tab.clone();
        no_reason.reason = None;
        assert!(no_reason.safe_detail().contains("cannot be resumed"));

        let op = OperationId::new();
        let cmd = resume_terminal_command(ok_tab, None, op).unwrap();
        assert_eq!(cmd.continuation, cont_ok);
        assert_eq!(cmd.target, resume_target);
        assert_eq!(cmd.operation, op);
        assert_eq!(
            resume_terminal_command(ok_tab, Some(op), OperationId::new()),
            Err(ResumeRejection::AlreadyResuming)
        );
        assert_eq!(
            resume_terminal_command(no_tab, None, OperationId::new()),
            Err(ResumeRejection::NotResumable)
        );

        let replacement = TerminalRef {
            daemon_generation: DaemonGeneration::new(),
            terminal_id: TerminalId::new(),
            workspace_id: ws,
            session_id: Some(sess),
            worktree_id: wt,
        };
        assert_eq!(
            accept_terminal_replacement(ok_tab, op, op, &replacement),
            Ok(replacement.clone())
        );
        assert_eq!(
            accept_terminal_replacement(ok_tab, op, OperationId::new(), &replacement),
            Err(ResumeRejection::OperationMismatch)
        );
        assert_eq!(
            accept_terminal_replacement(no_tab, op, op, &replacement),
            Err(ResumeRejection::NotResumable)
        );
        assert_eq!(
            accept_terminal_replacement(ok_tab, op, op, &term_ok),
            Err(ResumeRejection::ReplacementNotFenced)
        );
        let mut wrong_ws = replacement.clone();
        wrong_ws.workspace_id = WorkspaceId::new();
        assert_eq!(
            accept_terminal_replacement(ok_tab, op, op, &wrong_ws),
            Err(ResumeRejection::ReplacementNotFenced)
        );
        let mut wrong_sess = replacement.clone();
        wrong_sess.session_id = None;
        assert_eq!(
            accept_terminal_replacement(ok_tab, op, op, &wrong_sess),
            Err(ResumeRejection::ReplacementNotFenced)
        );
        let mut wrong_worktree = replacement;
        wrong_worktree.worktree_id = WorktreeId::new();
        assert_eq!(
            accept_terminal_replacement(ok_tab, op, op, &wrong_worktree),
            Err(ResumeRejection::ReplacementNotFenced)
        );

        // Screen checkpoints map covers both Agent and Terminal items in workspace.
        assert!(extract_screen_checkpoints(&plan, WorkspaceId::new()).is_empty());
        let checkpoints = extract_screen_checkpoints(&plan, ws);
        assert_eq!(checkpoints.len(), 2);
        assert_eq!(checkpoints.get(&term_ok), Some(&cp_ref));
        assert_eq!(checkpoints.get(&term_agent), Some(&cp_ref));

        // History screen decode produces escape-stripped rows and deterministic UTC banner.
        let mut vt = VtScreen::new(4, 30);
        vt.advance(b"\x1b[31mHELLO-HISTORY\x1b[0m\r\nsecond line");
        let observed_at = Utc.with_ymd_and_hms(2026, 12, 2, 15, 4, 5).unwrap();
        let reply = HistorySnapshotReply {
            terminal: term_ok,
            observed_at,
            checkpoint: vt.checkpoint(),
        };
        let history: InterruptedScreenHistory = decode_history_screen(&reply).unwrap();
        assert_eq!(
            history.banner(),
            "[History · last observed 2026-12-02 15:04:05 UTC · not live]"
        );
        assert!(history.rows.iter().any(|r| r.contains("HELLO-HISTORY")));
        assert!(history.rows.iter().all(|r| !r.contains('\x1b')));

        let mut bad_reply = reply;
        bad_reply.checkpoint.schema_version = 999;
        assert!(decode_history_screen(&bad_reply).is_err());
    }
}
