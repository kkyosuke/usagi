//! Durable, secret-free display intent for TUI Agent tabs.
//!
//! This state is deliberately not a runtime registry. Daemon inventories remain
//! authoritative for liveness and PTY ownership; this module only reconciles
//! their exact resource fences with the user's saved order and selection.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use usagi_core::domain::agent::{AgentInventory, AgentRuntimeInventoryState};
use usagi_core::domain::id::{AgentContinuationRef, SessionId, TerminalRef, WorkspaceId};
use usagi_core::domain::terminal_launch::{TerminalInventoryEntry, TerminalKind};

/// Current on-disk schema understood by the Agent-tab intent store.
///
/// Schema 2 distinguishes current user-owned interrupted-tab dismissals from
/// schema 1 values written before Agent close changed to terminate live
/// runtimes. The file adapter migrates schema 1 by clearing those legacy hide
/// flags once.
pub const AGENT_TAB_INTENT_SCHEMA: u32 = 2;

/// One continuation-backed tab slot in the user's saved order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentTabSlotIntent {
    /// Daemon-issued, provider-neutral conversation lineage.
    pub continuation: AgentContinuationRef,
    /// Last exact terminal fence observed for this lineage.
    pub terminal: TerminalRef,
}

/// Ordered Agent slots and saved selection for one root/session target.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentTabTargetIntent {
    /// Absent for the workspace root, present for a managed session.
    pub session_id: Option<SessionId>,
    pub tabs: Vec<AgentTabSlotIntent>,
    /// Agent selection only. A selected generic terminal is represented by
    /// `None` because generic pane intent is intentionally not persisted here.
    pub selected: Option<AgentContinuationRef>,
}

/// Versioned workspace-scoped TUI display intent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentTabIntent {
    pub schema: u32,
    pub workspace_id: WorkspaceId,
    /// Monotonic store revision used as a compare-and-swap fence.
    pub revision: u64,
    pub targets: Vec<AgentTabTargetIntent>,
    /// Conversation lineages the user explicitly removed from the tab strip.
    /// A dismissal is durable across inventory refresh and TUI restart.
    pub dismissed: BTreeSet<AgentContinuationRef>,
    /// Terminal-scoped close intent for a live Agent whose continuation has not
    /// been observed yet.
    ///
    /// The field remains optional so schema 1 files can be decoded by the file
    /// adapter before their one-time migration.
    #[serde(default)]
    pub dismissed_terminals: BTreeSet<TerminalRef>,
}

impl AgentTabIntent {
    /// Empty intent used for a workspace with no prior state or ignored legacy
    /// state. No identity is inferred from names or paths.
    #[must_use]
    pub fn empty(workspace_id: WorkspaceId) -> Self {
        Self {
            schema: AGENT_TAB_INTENT_SCHEMA,
            workspace_id,
            revision: 0,
            targets: Vec::new(),
            dismissed: BTreeSet::new(),
            dismissed_terminals: BTreeSet::new(),
        }
    }

    /// A stable display label containing no provider-native metadata.
    #[must_use]
    pub fn safe_label(continuation: AgentContinuationRef) -> String {
        let id = continuation.as_str();
        format!("Agent {}", &id[..8])
    }

    /// A safe live-tab label when observation has not supplied a continuation.
    #[must_use]
    pub fn safe_label_or_fallback(continuation: Option<AgentContinuationRef>) -> String {
        continuation.map_or_else(|| "Agent".to_owned(), Self::safe_label)
    }

    /// Validate the workspace scope and stable-key uniqueness of persisted
    /// state before it participates in reconciliation.
    ///
    /// # Errors
    ///
    /// Returns a non-sensitive reason when the state cannot be trusted.
    pub fn validate(&self, expected_workspace: WorkspaceId) -> Result<(), IntentValidationError> {
        if self.schema != AGENT_TAB_INTENT_SCHEMA {
            return Err(IntentValidationError::UnsupportedSchema);
        }
        if self.workspace_id != expected_workspace {
            return Err(IntentValidationError::WorkspaceMismatch);
        }
        let mut targets = BTreeSet::new();
        let mut continuations = BTreeSet::new();
        for target in &self.targets {
            if !targets.insert(target.session_id) {
                return Err(IntentValidationError::DuplicateTarget);
            }
            for slot in &target.tabs {
                if slot.terminal.workspace_id != expected_workspace
                    || slot.terminal.session_id != target.session_id
                {
                    return Err(IntentValidationError::ScopeMismatch);
                }
                if !continuations.insert(slot.continuation) {
                    return Err(IntentValidationError::DuplicateContinuation);
                }
            }
            if let Some(selected) = target.selected
                && (self.dismissed.contains(&selected)
                    || !target.tabs.iter().any(|slot| slot.continuation == selected))
            {
                return Err(IntentValidationError::InvalidSelection);
            }
        }
        if !self
            .dismissed
            .iter()
            .all(|continuation| continuations.contains(continuation))
        {
            return Err(IntentValidationError::InvalidDismissal);
        }
        // A deferred fence has no lineage yet, so it is only checked for scope.
        // The set itself keeps it unique.
        if self
            .dismissed_terminals
            .iter()
            .any(|terminal| terminal.workspace_id != expected_workspace)
        {
            return Err(IntentValidationError::ScopeMismatch);
        }
        Ok(())
    }

    /// Apply one stable-key mutation to the latest state. This is safe to call
    /// after a CAS conflict because it never replaces the whole snapshot.
    pub fn apply(&mut self, mutation: AgentTabIntentMutation) -> Option<AgentTabProjection> {
        match mutation {
            AgentTabIntentMutation::Observe {
                terminals,
                agents,
                allowed_sessions,
            } => Some(self.reconcile(&terminals, &agents, &allowed_sessions)),
            AgentTabIntentMutation::Upsert {
                session_id,
                continuation,
                terminal,
                select,
            } => {
                self.upsert(session_id, continuation, terminal, select);
                None
            }
            AgentTabIntentMutation::Select {
                session_id,
                continuation,
            } => {
                self.select(session_id, continuation);
                None
            }
            AgentTabIntentMutation::Dismiss { continuation } => {
                self.dismiss(continuation);
                None
            }
            AgentTabIntentMutation::DismissInterrupted {
                session_id,
                continuation,
                terminal,
            } => {
                // Interrupted inventory can discover a lineage after local tab
                // intent was lost. Bind its exact, already-validated scope and
                // dismiss it in one durable mutation so refresh cannot restore
                // the just-closed tab.
                if !self.targets.iter().any(|target| {
                    target
                        .tabs
                        .iter()
                        .any(|slot| slot.continuation == continuation)
                }) {
                    self.upsert(session_id, continuation, terminal, false);
                }
                self.dismiss(continuation);
                None
            }
            AgentTabIntentMutation::DismissTerminal { terminal } => {
                self.dismiss_terminal(&terminal);
                None
            }
            AgentTabIntentMutation::DismissTerminalAndSelect {
                terminal,
                session_id,
                selected,
            } => {
                let _ = self.apply(AgentTabIntentMutation::DismissTerminal { terminal });
                let _ = self.apply(AgentTabIntentMutation::Select {
                    session_id,
                    continuation: selected,
                });
                None
            }
            AgentTabIntentMutation::Reopen { continuation } => {
                self.dismissed.remove(&continuation);
                None
            }
            AgentTabIntentMutation::Reorder {
                session_id,
                continuations,
            } => {
                self.reorder(session_id, &continuations);
                None
            }
        }
    }

    fn select(
        &mut self,
        session_id: Option<SessionId>,
        continuation: Option<AgentContinuationRef>,
    ) {
        if let Some(target) = self
            .targets
            .iter_mut()
            .find(|target| target.session_id == session_id)
            && continuation.is_none_or(|candidate| {
                !self.dismissed.contains(&candidate)
                    && target
                        .tabs
                        .iter()
                        .any(|slot| slot.continuation == candidate)
            })
        {
            target.selected = continuation;
        }
    }

    fn dismiss(&mut self, continuation: AgentContinuationRef) {
        if self.targets.iter().any(|target| {
            target
                .tabs
                .iter()
                .any(|slot| slot.continuation == continuation)
        }) {
            self.dismissed.insert(continuation);
            self.repair_selections();
        }
    }

    /// Project a stale observation after a compare-and-swap conflict without
    /// substituting any saved exact terminal fence or discovering a new slot.
    /// A saved lineage absent from the observation is omitted until a fresh
    /// observation can prove its latest [`TerminalRef`].
    #[must_use]
    pub fn projected_exact(
        &self,
        terminals: &[TerminalInventoryEntry],
        agents: &AgentInventory,
        allowed_sessions: &BTreeSet<SessionId>,
    ) -> AgentTabProjection {
        let mut copy = self.clone();
        copy.reconcile_with_policy(terminals, agents, allowed_sessions, false)
    }

    fn target_mut(&mut self, session_id: Option<SessionId>) -> &mut AgentTabTargetIntent {
        if let Some(index) = self
            .targets
            .iter()
            .position(|target| target.session_id == session_id)
        {
            return &mut self.targets[index];
        }
        self.targets.push(AgentTabTargetIntent {
            session_id,
            tabs: Vec::new(),
            selected: None,
        });
        self.targets
            .last_mut()
            .expect("pushing an Agent target leaves one target")
    }

    fn upsert(
        &mut self,
        session_id: Option<SessionId>,
        continuation: AgentContinuationRef,
        terminal: TerminalRef,
        select: bool,
    ) {
        let target = self.target_mut(session_id);
        if let Some(slot) = target
            .tabs
            .iter_mut()
            .find(|slot| slot.continuation == continuation)
        {
            slot.terminal = terminal;
        } else {
            target.tabs.push(AgentTabSlotIntent {
                continuation,
                terminal,
            });
        }
        if select {
            target.selected = Some(continuation);
        }
    }

    fn reorder(&mut self, session_id: Option<SessionId>, continuations: &[AgentContinuationRef]) {
        let Some(target) = self
            .targets
            .iter_mut()
            .find(|target| target.session_id == session_id)
        else {
            return;
        };
        let mut old = std::mem::take(&mut target.tabs);
        for continuation in continuations {
            if let Some(index) = old
                .iter()
                .position(|slot| slot.continuation == *continuation)
            {
                target.tabs.push(old.remove(index));
            }
        }
        target.tabs.extend(old);
    }

    /// The lineage a saved slot has already bound to this exact terminal.
    fn continuation_of(&self, terminal: &TerminalRef) -> Option<AgentContinuationRef> {
        self.targets
            .iter()
            .flat_map(|target| &target.tabs)
            .find(|slot| slot.terminal.fences(terminal))
            .map(|slot| slot.continuation)
    }

    /// Whether this exact terminal is already closed, either through a deferred
    /// fence or through the lineage a saved slot binds to it.
    #[must_use]
    pub fn dismisses_terminal(&self, terminal: &TerminalRef) -> bool {
        self.dismissed_terminals.contains(terminal)
            || self
                .continuation_of(terminal)
                .is_some_and(|continuation| self.dismissed.contains(&continuation))
    }

    /// Close one live tab whose lineage the display intent may not know yet.
    ///
    /// A slot that already binds the exact terminal makes the close a normal
    /// lineage dismissal; otherwise the exact fence is kept until an observation
    /// can promote it.
    fn dismiss_terminal(&mut self, terminal: &TerminalRef) {
        if let Some(continuation) = self.continuation_of(terminal) {
            self.dismissed.insert(continuation);
            self.repair_selections();
            return;
        }
        self.dismissed_terminals.insert(terminal.clone());
    }

    /// Bind every deferred fence the observation now proves to its lineage, so
    /// the close survives as a continuation that later reconciles, reopen lists,
    /// and replacement runtimes all reason about.
    ///
    /// A fence the observation does not mention is kept: inventory absence is
    /// never a retention signal.
    fn promote_deferred_dismissals(
        &mut self,
        live: &BTreeMap<AgentContinuationRef, Vec<TerminalRef>>,
    ) {
        let promoted = self
            .dismissed_terminals
            .iter()
            .filter_map(|fence| {
                live.iter()
                    .find(|(_, candidates)| {
                        candidates.iter().any(|candidate| candidate.fences(fence))
                    })
                    .map(|(continuation, _)| (fence.clone(), *continuation))
            })
            .collect::<Vec<_>>();
        if promoted.is_empty() {
            return;
        }
        for (fence, continuation) in promoted {
            self.dismissed_terminals.remove(&fence);
            self.dismissed.insert(continuation);
        }
        self.repair_selections();
    }

    fn repair_selections(&mut self) {
        for target in &mut self.targets {
            // `None` is a durable statement that a generic (or empty) tab was
            // selected. Closing an unrelated Agent must not manufacture an
            // Agent selection and steal foreground on the next restore.
            if target.selected.is_some() {
                target.selected = repaired_selection(target, &self.dismissed, &|_| true);
            }
        }
    }

    fn reconcile(
        &mut self,
        terminals: &[TerminalInventoryEntry],
        agents: &AgentInventory,
        allowed_sessions: &BTreeSet<SessionId>,
    ) -> AgentTabProjection {
        self.reconcile_with_policy(terminals, agents, allowed_sessions, true)
    }

    /// Drop the scopes the successfully refreshed managed-session set proves
    /// gone. A vanished target leaves with only the dismissals its own slots
    /// owned and the deferred fences of its own terminals, so validation cannot
    /// observe orphan keys and unrelated targets keep their close intent.
    fn retain_allowed_scopes(&mut self, allowed_sessions: &BTreeSet<SessionId>) {
        let removed = self
            .targets
            .iter()
            .filter(|target| !target_allowed(target.session_id, allowed_sessions))
            .flat_map(|target| target.tabs.iter().map(|slot| slot.continuation))
            .collect::<BTreeSet<_>>();
        self.targets
            .retain(|target| target_allowed(target.session_id, allowed_sessions));
        self.dismissed
            .retain(|continuation| !removed.contains(continuation));
        self.dismissed_terminals
            .retain(|terminal| target_allowed(terminal.session_id, allowed_sessions));
    }

    fn reconcile_with_policy(
        &mut self,
        terminals: &[TerminalInventoryEntry],
        agents: &AgentInventory,
        allowed_sessions: &BTreeSet<SessionId>,
        may_replace_or_discover: bool,
    ) -> AgentTabProjection {
        if self.schema != AGENT_TAB_INTENT_SCHEMA || agents.workspace_id != self.workspace_id {
            return AgentTabProjection::default();
        }

        let live = inventory_set(self.workspace_id, terminals, agents, allowed_sessions);
        self.retain_allowed_scopes(allowed_sessions);
        let mut claimed = BTreeSet::new();
        for target in &mut self.targets {
            target.tabs.retain_mut(|slot| {
                let Some(candidates) = live.get(&slot.continuation) else {
                    // Inventory absence is never a retention/GC signal. A dormant
                    // slot remains durable until an explicit future policy owns
                    // its collection.
                    return true;
                };
                let candidate = candidates
                    .iter()
                    .find(|candidate| candidate.fences(&slot.terminal))
                    .or_else(|| {
                        may_replace_or_discover
                            .then(|| {
                                candidates
                                    .iter()
                                    .find(|candidate| same_attach_domain(&slot.terminal, candidate))
                            })
                            .flatten()
                    });
                let Some(candidate) = candidate else {
                    // On a stale CAS projection the continuation is already
                    // owned by this latest durable slot. Do not rediscover the
                    // stale candidate as a second slot below.
                    claimed.insert(slot.continuation);
                    return true;
                };
                if candidate.session_id != target.session_id || claimed.contains(&slot.continuation)
                {
                    return false;
                }
                slot.terminal = candidate.clone();
                claimed.insert(slot.continuation);
                true
            });
        }

        let mut unclaimed = if may_replace_or_discover {
            live.iter()
                .filter(|(continuation, _)| !claimed.contains(continuation))
                .filter_map(|(continuation, terminals)| {
                    terminals.first().map(|terminal| (*continuation, terminal))
                })
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        };
        unclaimed
            .sort_by_key(|&(continuation, terminal)| (terminal.session_id, continuation, terminal));
        for (continuation, terminal) in unclaimed {
            self.target_mut(terminal.session_id)
                .tabs
                .push(AgentTabSlotIntent {
                    continuation,
                    terminal: terminal.clone(),
                });
        }
        // Discovery has run, so every live lineage owns a slot and a promoted
        // dismissal cannot leave `dismissed` pointing at an unknown key.
        self.promote_deferred_dismissals(&live);

        let mut projection = AgentTabProjection::default();
        for target in &mut self.targets {
            let selected = target.selected.and_then(|_| {
                repaired_selection(target, &self.dismissed, &|slot| {
                    live.get(&slot.continuation)
                        .is_some_and(|items| items.iter().any(|item| item.fences(&slot.terminal)))
                })
            });
            // An observation may omit the saved foreground lineage. Use an
            // available fallback for this projection, but do not make absence
            // authoritative in the persisted display intent.
            let tabs = target
                .tabs
                .iter()
                .filter(|slot| !self.dismissed.contains(&slot.continuation))
                .filter(|slot| {
                    live.get(&slot.continuation)
                        .is_some_and(|items| items.iter().any(|item| item.fences(&slot.terminal)))
                })
                .cloned()
                .collect::<Vec<_>>();
            if !tabs.is_empty() {
                projection.targets.push(AgentTabTargetProjection {
                    session_id: target.session_id,
                    tabs,
                    selected,
                });
            }
        }
        projection
    }
}

fn same_attach_domain(saved: &TerminalRef, candidate: &TerminalRef) -> bool {
    saved.daemon_generation == candidate.daemon_generation
        && saved.workspace_id == candidate.workspace_id
        && saved.session_id == candidate.session_id
        && saved.worktree_id == candidate.worktree_id
}

/// Safe reason a persisted Agent-tab intent cannot be trusted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IntentValidationError {
    UnsupportedSchema,
    WorkspaceMismatch,
    DuplicateTarget,
    ScopeMismatch,
    DuplicateContinuation,
    InvalidSelection,
    InvalidDismissal,
}

fn target_allowed(session_id: Option<SessionId>, allowed_sessions: &BTreeSet<SessionId>) -> bool {
    session_id.is_none_or(|id| allowed_sessions.contains(&id))
}

fn inventory_set(
    workspace: WorkspaceId,
    terminals: &[TerminalInventoryEntry],
    agents: &AgentInventory,
    allowed_sessions: &BTreeSet<SessionId>,
) -> BTreeMap<AgentContinuationRef, Vec<TerminalRef>> {
    let trusted_live = |terminal: &TerminalRef| {
        terminal.workspace_id == workspace
            && target_allowed(terminal.session_id, allowed_sessions)
            && terminals.iter().any(|entry| {
                entry.live && entry.kind == TerminalKind::Agent && entry.terminal.fences(terminal)
            })
    };
    let mut live: BTreeMap<AgentContinuationRef, Vec<TerminalRef>> = BTreeMap::new();
    for item in &agents.runtimes {
        if item.state == AgentRuntimeInventoryState::Live && trusted_live(&item.runtime.terminal) {
            live.entry(item.continuation)
                .or_default()
                .push(item.runtime.terminal.clone());
        }
    }
    for candidates in live.values_mut() {
        candidates.sort();
        candidates.dedup();
    }
    live
}

fn repaired_selection(
    target: &AgentTabTargetIntent,
    dismissed: &BTreeSet<AgentContinuationRef>,
    is_available: &dyn Fn(&AgentTabSlotIntent) -> bool,
) -> Option<AgentContinuationRef> {
    let available =
        |slot: &AgentTabSlotIntent| !dismissed.contains(&slot.continuation) && is_available(slot);
    if let Some(selected) = target.selected {
        if target
            .tabs
            .iter()
            .any(|slot| slot.continuation == selected && available(slot))
        {
            return Some(selected);
        }
        if let Some(index) = target
            .tabs
            .iter()
            .position(|slot| slot.continuation == selected)
        {
            return target.tabs[index..]
                .iter()
                .chain(target.tabs[..index].iter())
                .find(|slot| available(slot))
                .map(|slot| slot.continuation);
        }
    }
    target
        .tabs
        .iter()
        .find(|slot| available(slot))
        .map(|slot| slot.continuation)
}

/// A stable-key mutation applied under the store lock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentTabIntentMutation {
    /// Reconcile a successful daemon observation. Absence never performs
    /// retention or garbage collection.
    Observe {
        terminals: Vec<TerminalInventoryEntry>,
        agents: AgentInventory,
        allowed_sessions: BTreeSet<SessionId>,
    },
    /// Record a newly admitted or replacement Agent runtime.
    Upsert {
        session_id: Option<SessionId>,
        continuation: AgentContinuationRef,
        terminal: TerminalRef,
        select: bool,
    },
    /// Persist the selected Agent lineage, or `None` when a generic/empty tab is
    /// selected.
    Select {
        session_id: Option<SessionId>,
        continuation: Option<AgentContinuationRef>,
    },
    /// Hide one lineage without stopping its runtime or provider conversation.
    Dismiss { continuation: AgentContinuationRef },
    /// Persistently remove one projected interrupted tab. Unlike [`Self::Dismiss`],
    /// this carries enough exact scope to create the durable slot when the
    /// lineage was discovered from daemon inventory alone.
    DismissInterrupted {
        session_id: Option<SessionId>,
        continuation: AgentContinuationRef,
        terminal: TerminalRef,
    },
    /// Hide one exact live terminal whose lineage has not been observed yet.
    /// The next observation that binds it promotes the close to its lineage.
    DismissTerminal { terminal: TerminalRef },
    /// Atomically hide one not-yet-observed live terminal and persist the
    /// successor chosen by the pane reducer.
    DismissTerminalAndSelect {
        terminal: TerminalRef,
        session_id: Option<SessionId>,
        selected: Option<AgentContinuationRef>,
    },
    /// Explicitly clear one dismissal. This does not spawn or resume anything.
    Reopen { continuation: AgentContinuationRef },
    /// Reorder known stable keys while preserving keys omitted by a stale writer.
    Reorder {
        session_id: Option<SessionId>,
        continuations: Vec<AgentContinuationRef>,
    },
}

/// Live Agent tabs to project for one target after reconciliation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentTabTargetProjection {
    pub session_id: Option<SessionId>,
    pub tabs: Vec<AgentTabSlotIntent>,
    pub selected: Option<AgentContinuationRef>,
}

/// Workspace-wide live projection. Dormant resumable slots remain in
/// [`AgentTabIntent`] for the interrupted-pane owner but are not emitted here.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AgentTabProjection {
    pub targets: Vec<AgentTabTargetProjection>,
}

/// Typed, display-safe failure at the TUI display-intent persistence boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentTabIntentError {
    /// The private store could not be locked, read, or atomically published.
    Unavailable,
    /// The on-disk schema is newer and must remain untouched.
    ReadOnlySchema,
    /// Another TUI changed the same causal action before it committed.
    ConcurrentChange,
    /// The proposed mutation or revision could not be trusted.
    InvalidMutation,
}

impl AgentTabIntentError {
    /// Secret-free feedback suitable for a TUI notice.
    #[must_use]
    pub const fn safe_message(self) -> &'static str {
        match self {
            Self::Unavailable => {
                "Agent tab state could not be saved; visible tabs were left unchanged"
            }
            Self::ReadOnlySchema => {
                "Agent tab state belongs to a newer usagi; visible tabs were left unchanged"
            }
            Self::ConcurrentChange => "Agent tabs changed in another TUI; retry the action",
            Self::InvalidMutation => {
                "Agent tab change was rejected; visible tabs were left unchanged"
            }
        }
    }
}

/// Failures produced by the IO-free mutation policy itself.
///
/// Store-only failures such as a future schema or a lock conflict cannot be
/// constructed here, so adapters do not need unreachable match arms.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgentTabIntentMutationError {
    /// The accepted causal write could not advance its revision.
    Unavailable,
    /// The proposed mutation or revision could not be trusted.
    InvalidMutation,
}

impl From<AgentTabIntentMutationError> for AgentTabIntentError {
    fn from(error: AgentTabIntentMutationError) -> Self {
        match error {
            AgentTabIntentMutationError::Unavailable => Self::Unavailable,
            AgentTabIntentMutationError::InvalidMutation => Self::InvalidMutation,
        }
    }
}

// 1 つの決定表を分けると読み手が追う状態が増えるため、この関数はまとめて置く。
#[allow(clippy::too_many_lines)]
/// Reconcile one mutation against the latest durable value under a caller-held
/// store lock.
///
/// This is the single source of truth for compare-and-swap conflicts and causal
/// close fencing. Persistence adapters own locking and atomic publication only;
/// in-memory test ports call this same policy.
///
/// # Errors
///
/// Returns [`AgentTabIntentMutationError::InvalidMutation`] when the expected revision
/// is ahead of durable state or the resulting state fails validation. Revision
/// exhaustion is reported as [`AgentTabIntentMutationError::Unavailable`] because the
/// accepted causal write cannot be published.
pub fn reconcile_agent_tab_intent_mutation(
    mut current: AgentTabIntent,
    expected_workspace: WorkspaceId,
    expected_revision: u64,
    mutation: AgentTabIntentMutation,
) -> Result<AgentTabIntentPortCommit, AgentTabIntentMutationError> {
    let cas_conflict = current.revision != expected_revision;
    if expected_revision > current.revision {
        return Err(AgentTabIntentMutationError::InvalidMutation);
    }
    let before = current.clone();
    // An accepted close is a causal write even when this key is already
    // dismissed. Otherwise a Reopen that loaded the current revision before
    // this close could clear the newer user intent. Unknown/authoritatively
    // removed keys remain inert.
    let force_close_fence = match &mutation {
        AgentTabIntentMutation::Dismiss { continuation }
        | AgentTabIntentMutation::DismissInterrupted { continuation, .. } => {
            current.targets.iter().any(|target| {
                target
                    .tabs
                    .iter()
                    .any(|slot| slot.continuation == *continuation)
            })
        }
        AgentTabIntentMutation::DismissTerminal { terminal }
        | AgentTabIntentMutation::DismissTerminalAndSelect { terminal, .. } => {
            current.dismisses_terminal(terminal)
        }
        _ => false,
    };
    let mut mutation_applied = true;
    let projection = if cas_conflict {
        match mutation {
            AgentTabIntentMutation::Observe {
                terminals,
                agents,
                allowed_sessions,
            } => {
                // Observe is not a stable-key delta. Return only a
                // latest-ref-exact projection, leave bytes untouched, and make
                // the controller redispatch under a fresh CAS fence before it
                // changes runtime state.
                mutation_applied = false;
                Some(current.projected_exact(&terminals, &agents, &allowed_sessions))
            }
            AgentTabIntentMutation::Reopen { continuation } => {
                // Reopen is anti-monotonic with Dismiss. If this stale writer
                // still sees the key closed, preserve the latest close and ask
                // the user to retry.
                mutation_applied = !current.dismissed.contains(&continuation);
                None
            }
            AgentTabIntentMutation::Upsert {
                session_id,
                continuation,
                terminal,
                select,
            } => {
                // A continuation/selection is a same-key register, not a
                // commutative delta. A stale admission may only be acknowledged
                // when the latest state already contains the exact value.
                let existing = current.targets.iter().find_map(|target| {
                    target
                        .tabs
                        .iter()
                        .find(|slot| slot.continuation == continuation)
                        .map(|slot| (target, slot))
                });
                mutation_applied = existing.is_some_and(|(target, slot)| {
                    target.session_id == session_id
                        && slot.terminal.fences(&terminal)
                        && (!select || target.selected == Some(continuation))
                        && !current.dismissed.contains(&continuation)
                });
                None
            }
            AgentTabIntentMutation::Select {
                session_id,
                continuation,
            } => {
                mutation_applied = current.targets.iter().any(|target| {
                    target.session_id == session_id && target.selected == continuation
                });
                None
            }
            AgentTabIntentMutation::Reorder {
                session_id,
                continuations,
            } => {
                mutation_applied = current
                    .targets
                    .iter()
                    .find(|target| target.session_id == session_id)
                    .is_some_and(|target| {
                        target
                            .tabs
                            .iter()
                            .map(|slot| slot.continuation)
                            .eq(continuations)
                    });
                None
            }
            AgentTabIntentMutation::Dismiss { continuation } => {
                current.apply(AgentTabIntentMutation::Dismiss { continuation })
            }
            AgentTabIntentMutation::DismissInterrupted {
                session_id,
                continuation,
                terminal,
            } => current.apply(AgentTabIntentMutation::DismissInterrupted {
                session_id,
                continuation,
                terminal,
            }),
            // A deferred close carries the exact terminal the user saw, so it
            // merges monotonically. Only the stale successor preview is dropped.
            AgentTabIntentMutation::DismissTerminal { terminal }
            | AgentTabIntentMutation::DismissTerminalAndSelect { terminal, .. } => {
                current.apply(AgentTabIntentMutation::DismissTerminal { terminal })
            }
        }
    } else {
        match mutation {
            AgentTabIntentMutation::Upsert {
                session_id,
                continuation,
                terminal,
                select: _,
            } if current.dismissed.contains(&continuation) => {
                // Upsert refreshes identity, but only Reopen is allowed to make
                // an explicitly closed lineage visible again.
                mutation_applied = false;
                current.apply(AgentTabIntentMutation::Upsert {
                    session_id,
                    continuation,
                    terminal,
                    select: false,
                })
            }
            mutation => current.apply(mutation),
        }
    };
    if current != before || force_close_fence {
        current.revision = current
            .revision
            .checked_add(1)
            .ok_or(AgentTabIntentMutationError::Unavailable)?;
        current
            .validate(expected_workspace)
            .map_err(|_| AgentTabIntentMutationError::InvalidMutation)?;
    }
    Ok(AgentTabIntentPortCommit {
        intent: current,
        projection,
        mutation_applied,
        cas_conflict,
    })
}

/// Workspace-scoped persistence boundary for the TUI-only display intent.
/// Implementations apply stable-key mutations under a file lock and return the
/// merged latest revision after a compare-and-swap conflict.
pub trait AgentTabIntentPort: Send {
    /// Load the latest valid display intent, treating missing or safely ignored
    /// legacy state as empty.
    ///
    /// # Errors
    ///
    /// Returns display-safe persistence feedback.
    fn load(&mut self, workspace: WorkspaceId) -> Result<AgentTabIntent, AgentTabIntentError>;

    /// Atomically merge one stable-key mutation into the latest revision.
    ///
    /// # Errors
    ///
    /// Returns display-safe lock, read, serialization, or publish feedback.
    fn mutate(
        &mut self,
        workspace: WorkspaceId,
        expected_revision: u64,
        mutation: AgentTabIntentMutation,
    ) -> Result<AgentTabIntentPortCommit, AgentTabIntentError>;
}

/// Result of one locked persistence mutation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentTabIntentPortCommit {
    pub intent: AgentTabIntent,
    pub projection: Option<AgentTabProjection>,
    /// Whether the requested mutation was causally accepted. A stale Observe
    /// or anti-monotonic Reopen may return the latest safe projection/state but
    /// still require a fresh retry.
    pub mutation_applied: bool,
    /// The caller observed an older revision; its stable-key delta was merged
    /// into the latest state instead of replacing it.
    pub cas_conflict: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use usagi_core::domain::agent::{
        AgentResumableInventoryItem, AgentResumeTarget, AgentRuntimeInventoryItem,
        ProviderResumeReason,
    };
    use usagi_core::domain::id::{
        AgentResumeSourceId, AgentRuntimeId, AgentRuntimeRef, DaemonGeneration, TerminalId,
        WorktreeId,
    };

    fn terminal(
        workspace: WorkspaceId,
        session: Option<SessionId>,
        worktree: WorktreeId,
    ) -> TerminalRef {
        TerminalRef {
            daemon_generation: DaemonGeneration::new(),
            terminal_id: TerminalId::new(),
            workspace_id: workspace,
            session_id: session,
            worktree_id: worktree,
        }
    }

    fn runtime(
        continuation: AgentContinuationRef,
        terminal: &TerminalRef,
        state: AgentRuntimeInventoryState,
    ) -> AgentRuntimeInventoryItem {
        AgentRuntimeInventoryItem {
            integration: None,
            reported_phase: None,
            operation_id: None,
            agent_id: None,
            launch_provenance: None,
            runtime: AgentRuntimeRef::new(
                AgentRuntimeId::new(),
                terminal.clone(),
                terminal.session_id,
            )
            .unwrap(),
            continuation,
            state,
            resumed_from: None,
        }
    }

    fn live_entry(terminal: TerminalRef) -> TerminalInventoryEntry {
        TerminalInventoryEntry {
            terminal,
            kind: TerminalKind::Agent,
            live: true,
        }
    }

    #[test]
    fn saved_order_selection_and_inventory_only_runtime_reconcile_once() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let worktree = WorktreeId::new();
        let first = AgentContinuationRef::new();
        let second = AgentContinuationRef::new();
        let discovered = AgentContinuationRef::new();
        let first_terminal = terminal(workspace, Some(session), worktree);
        let second_terminal = terminal(workspace, Some(session), worktree);
        let discovered_terminal = terminal(workspace, Some(session), worktree);
        let mut intent = AgentTabIntent::empty(workspace);
        intent.upsert(Some(session), second, second_terminal.clone(), false);
        intent.upsert(Some(session), first, first_terminal.clone(), true);

        let inventory = AgentInventory {
            workspace_id: workspace,
            runtimes: vec![
                runtime(first, &first_terminal, AgentRuntimeInventoryState::Live),
                runtime(
                    discovered,
                    &discovered_terminal,
                    AgentRuntimeInventoryState::Live,
                ),
                runtime(second, &second_terminal, AgentRuntimeInventoryState::Live),
            ],
            resumable: Vec::new(),
        };
        let terminals = vec![
            live_entry(discovered_terminal),
            live_entry(first_terminal.clone()),
            live_entry(second_terminal),
            live_entry(first_terminal),
        ];
        let projection = intent.reconcile(&terminals, &inventory, &BTreeSet::from([session]));
        assert_eq!(projection.targets.len(), 1);
        let target = &projection.targets[0];
        assert_eq!(
            target
                .tabs
                .iter()
                .map(|slot| slot.continuation)
                .collect::<Vec<_>>(),
            [second, first, discovered]
        );
        assert_eq!(target.selected, Some(first));
        assert_eq!(intent.targets[0].tabs, target.tabs);
    }

    #[test]
    fn interrupted_dismissal_creates_a_durable_slot_before_hiding_the_lineage() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let worktree = WorktreeId::new();
        let continuation = AgentContinuationRef::new();
        let interrupted_terminal = terminal(workspace, Some(session), worktree);
        let mut intent = AgentTabIntent::empty(workspace);

        intent.apply(AgentTabIntentMutation::DismissInterrupted {
            session_id: Some(session),
            continuation,
            terminal: interrupted_terminal.clone(),
        });

        assert_eq!(intent.targets.len(), 1);
        assert_eq!(intent.targets[0].session_id, Some(session));
        assert_eq!(intent.targets[0].tabs.len(), 1);
        assert_eq!(intent.targets[0].tabs[0].continuation, continuation);
        assert!(
            intent.targets[0].tabs[0]
                .terminal
                .fences(&interrupted_terminal)
        );
        assert_eq!(intent.dismissed, BTreeSet::from([continuation]));
        assert!(intent.dismissed_terminals.is_empty());
        assert_eq!(intent.validate(workspace), Ok(()));

        // If the same lineage later becomes live, the explicit removal still
        // suppresses it until an explicit reopen clears this exact key.
        let projection = intent
            .apply(AgentTabIntentMutation::Observe {
                terminals: vec![live_entry(interrupted_terminal.clone())],
                agents: AgentInventory {
                    workspace_id: workspace,
                    runtimes: vec![runtime(
                        continuation,
                        &interrupted_terminal,
                        AgentRuntimeInventoryState::Live,
                    )],
                    resumable: Vec::new(),
                },
                allowed_sessions: BTreeSet::from([session]),
            })
            .expect("observation projects live Agents");
        assert_eq!(projection.targets, [] as [AgentTabTargetProjection; 0]);
        assert_eq!(intent.dismissed, BTreeSet::from([continuation]));

        // A stale close still wins on visibility, but it must not replace a
        // newer exact terminal already bound to the same lineage.
        let replacement = terminal(workspace, Some(session), worktree);
        intent.apply(AgentTabIntentMutation::Upsert {
            session_id: Some(session),
            continuation,
            terminal: replacement.clone(),
            select: false,
        });
        intent.apply(AgentTabIntentMutation::Reopen { continuation });
        intent.apply(AgentTabIntentMutation::DismissInterrupted {
            session_id: Some(session),
            continuation,
            terminal: interrupted_terminal,
        });
        assert!(intent.targets[0].tabs[0].terminal.fences(&replacement));
        assert_eq!(intent.dismissed, BTreeSet::from([continuation]));
    }

    #[test]
    fn dismissal_suppresses_replacement_and_reopen_only_clears_that_lineage() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let worktree = WorktreeId::new();
        let closed = AgentContinuationRef::new();
        let other = AgentContinuationRef::new();
        let old = terminal(workspace, Some(session), worktree);
        let mut replacement = old.clone();
        replacement.terminal_id = TerminalId::new();
        let other_terminal = terminal(workspace, Some(session), worktree);
        let mut intent = AgentTabIntent::empty(workspace);
        intent.upsert(Some(session), closed, old, true);
        intent.upsert(Some(session), other, other_terminal.clone(), false);
        intent.apply(AgentTabIntentMutation::Dismiss {
            continuation: closed,
        });
        let inventory = AgentInventory {
            workspace_id: workspace,
            runtimes: vec![
                runtime(closed, &replacement, AgentRuntimeInventoryState::Live),
                runtime(other, &other_terminal, AgentRuntimeInventoryState::Live),
            ],
            resumable: Vec::new(),
        };
        let terminals = vec![live_entry(replacement), live_entry(other_terminal)];
        let first = intent.reconcile(&terminals, &inventory, &BTreeSet::from([session]));
        assert_eq!(first.targets[0].tabs.len(), 1);
        assert_eq!(first.targets[0].tabs[0].continuation, other);
        assert_eq!(first.targets[0].selected, Some(other));

        intent.apply(AgentTabIntentMutation::Reopen {
            continuation: closed,
        });
        let reopened = intent
            .apply(AgentTabIntentMutation::Observe {
                terminals,
                agents: inventory,
                allowed_sessions: BTreeSet::from([session]),
            })
            .unwrap();
        assert_eq!(reopened.targets[0].tabs.len(), 2);
        assert!(!intent.dismissed.contains(&closed));
        assert_eq!(AgentTabIntent::safe_label(closed).len(), "Agent ".len() + 8);
        assert_eq!(
            AgentTabIntent::safe_label_or_fallback(Some(closed)),
            AgentTabIntent::safe_label(closed)
        );
        assert_eq!(AgentTabIntent::safe_label_or_fallback(None), "Agent");
    }

    #[test]
    fn a_close_before_observation_is_promoted_to_its_lineage_and_never_reappears() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let worktree = WorktreeId::new();
        let closed = AgentContinuationRef::new();
        let surviving = AgentContinuationRef::new();
        let closed_terminal = terminal(workspace, Some(session), worktree);
        let surviving_terminal = terminal(workspace, Some(session), worktree);
        // Nothing is saved yet: both live Agents are only identified by their
        // terminal fence, so the close cannot name a lineage.
        let mut intent = AgentTabIntent::empty(workspace);
        intent.apply(AgentTabIntentMutation::DismissTerminalAndSelect {
            terminal: closed_terminal.clone(),
            session_id: Some(session),
            selected: None,
        });
        assert!(intent.dismissed_terminals.contains(&closed_terminal));
        assert!(intent.dismissed.is_empty());
        assert_eq!(intent.validate(workspace), Ok(()));

        let inventory = AgentInventory {
            workspace_id: workspace,
            runtimes: vec![
                runtime(closed, &closed_terminal, AgentRuntimeInventoryState::Live),
                runtime(
                    surviving,
                    &surviving_terminal,
                    AgentRuntimeInventoryState::Live,
                ),
            ],
            resumable: Vec::new(),
        };
        let terminals = vec![
            live_entry(closed_terminal.clone()),
            live_entry(surviving_terminal),
        ];
        let allowed = BTreeSet::from([session]);
        let projection = intent.reconcile(&terminals, &inventory, &allowed);

        assert_eq!(projection.targets.len(), 1);
        assert_eq!(
            projection.targets[0]
                .tabs
                .iter()
                .map(|slot| slot.continuation)
                .collect::<Vec<_>>(),
            [surviving]
        );
        // The successor had no observed lineage either, so the durable
        // selection stays `None` rather than manufacturing an Agent selection.
        assert_eq!(projection.targets[0].selected, None);
        assert_eq!(intent.dismissed, BTreeSet::from([closed]));
        assert!(intent.dismissed_terminals.is_empty());
        assert_eq!(intent.validate(workspace), Ok(()));

        // A reconnect replay and a replacement incarnation of the promoted
        // lineage stay closed; only an explicit reopen brings it back.
        let mut replacement = closed_terminal;
        replacement.terminal_id = TerminalId::new();
        let replaced = AgentInventory {
            workspace_id: workspace,
            runtimes: vec![runtime(
                closed,
                &replacement,
                AgentRuntimeInventoryState::Live,
            )],
            resumable: Vec::new(),
        };
        assert_eq!(
            intent
                .reconcile(&[live_entry(replacement.clone())], &replaced, &allowed)
                .targets,
            [] as [AgentTabTargetProjection; 0]
        );
        intent.apply(AgentTabIntentMutation::Reopen {
            continuation: closed,
        });
        assert_eq!(
            intent
                .apply(AgentTabIntentMutation::Observe {
                    terminals: vec![live_entry(replacement)],
                    agents: replaced,
                    allowed_sessions: allowed,
                })
                .unwrap()
                .targets[0]
                .tabs
                .len(),
            1
        );
    }

    #[test]
    fn a_deferred_fence_hides_only_its_own_terminal_and_survives_absence() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let worktree = WorktreeId::new();
        let other = AgentContinuationRef::new();
        let closed_terminal = terminal(workspace, Some(session), worktree);
        let other_terminal = terminal(workspace, Some(session), worktree);
        let mut intent = AgentTabIntent::empty(workspace);
        intent.apply(AgentTabIntentMutation::DismissTerminal {
            terminal: closed_terminal.clone(),
        });

        // The closed terminal is missing from this observation, so nothing binds
        // it. Absence is not a promotion, a GC, nor a reason to hide another
        // live incarnation.
        let inventory = AgentInventory {
            workspace_id: workspace,
            runtimes: vec![runtime(
                other,
                &other_terminal,
                AgentRuntimeInventoryState::Live,
            )],
            resumable: Vec::new(),
        };
        let projection = intent.reconcile(
            &[live_entry(other_terminal)],
            &inventory,
            &BTreeSet::from([session]),
        );

        assert_eq!(projection.targets[0].tabs.len(), 1);
        assert_eq!(projection.targets[0].tabs[0].continuation, other);
        assert_eq!(
            intent.dismissed_terminals,
            BTreeSet::from([closed_terminal])
        );
        assert!(intent.dismissed.is_empty());
        assert_eq!(intent.validate(workspace), Ok(()));
    }

    #[test]
    fn a_known_terminal_closes_its_lineage_and_a_removed_session_drops_its_fence() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let worktree = WorktreeId::new();
        let continuation = AgentContinuationRef::new();
        let saved = terminal(workspace, Some(session), worktree);
        let root_fence = terminal(workspace, None, WorktreeId::new());
        let mut intent = AgentTabIntent::empty(workspace);
        intent.upsert(Some(session), continuation, saved.clone(), true);
        assert!(!intent.dismisses_terminal(&saved));

        // The latest state already binds this exact terminal (a stale writer's
        // deferred close merging after a fresh observation), so the close lands
        // directly on the lineage.
        intent.apply(AgentTabIntentMutation::DismissTerminal {
            terminal: saved.clone(),
        });
        assert_eq!(intent.dismissed, BTreeSet::from([continuation]));
        assert!(intent.dismissed_terminals.is_empty());
        assert_eq!(intent.targets[0].selected, None);
        assert!(intent.dismisses_terminal(&saved));

        // A fence whose session is authoritatively gone leaves with its slots;
        // a root fence is unaffected.
        let session_fence = terminal(workspace, Some(session), worktree);
        intent.dismissed_terminals.insert(session_fence.clone());
        intent.dismissed_terminals.insert(root_fence.clone());
        let absent = AgentInventory {
            workspace_id: workspace,
            runtimes: Vec::new(),
            resumable: Vec::new(),
        };
        intent.reconcile(&[], &absent, &BTreeSet::new());
        assert_eq!(intent.dismissed_terminals, BTreeSet::from([root_fence]));
        assert!(!intent.dismisses_terminal(&session_fence));
        assert_eq!(intent.validate(workspace), Ok(()));

        let mut foreign = AgentTabIntent::empty(workspace);
        foreign
            .dismissed_terminals
            .insert(terminal(WorkspaceId::new(), None, WorktreeId::new()));
        assert_eq!(
            foreign.validate(workspace),
            Err(IntentValidationError::ScopeMismatch)
        );
    }

    #[test]
    fn a_stale_projection_hides_a_deferred_close_without_discovering_it() {
        let workspace = WorkspaceId::new();
        let worktree = WorktreeId::new();
        let continuation = AgentContinuationRef::new();
        let saved = terminal(workspace, None, worktree);
        let mut intent = AgentTabIntent::empty(workspace);
        intent.upsert(None, continuation, saved.clone(), true);
        // A concurrent writer bound this lineage after the deferred close was
        // recorded, so the saved state carries both keys at once.
        intent.dismissed_terminals.insert(saved.clone());
        let inventory = AgentInventory {
            workspace_id: workspace,
            runtimes: vec![runtime(
                continuation,
                &saved,
                AgentRuntimeInventoryState::Live,
            )],
            resumable: Vec::new(),
        };

        let before = intent.clone();
        assert_eq!(
            intent
                .projected_exact(&[live_entry(saved)], &inventory, &BTreeSet::new())
                .targets,
            [] as [AgentTabTargetProjection; 0]
        );
        assert_eq!(intent, before);
    }

    #[test]
    fn upsert_never_reopens_an_explicitly_dismissed_lineage() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let worktree = WorktreeId::new();
        let continuation = AgentContinuationRef::new();
        let old = terminal(workspace, Some(session), worktree);
        let mut replacement = old.clone();
        replacement.terminal_id = TerminalId::new();
        let mut intent = AgentTabIntent::empty(workspace);
        intent.upsert(Some(session), continuation, old, true);
        intent.apply(AgentTabIntentMutation::Dismiss { continuation });

        intent.apply(AgentTabIntentMutation::Upsert {
            session_id: Some(session),
            continuation,
            terminal: replacement.clone(),
            select: true,
        });

        assert!(intent.dismissed.contains(&continuation));
        assert!(intent.targets[0].tabs[0].terminal.fences(&replacement));
        let inventory = AgentInventory {
            workspace_id: workspace,
            runtimes: vec![runtime(
                continuation,
                &replacement,
                AgentRuntimeInventoryState::Live,
            )],
            resumable: Vec::new(),
        };
        assert_eq!(
            intent
                .apply(AgentTabIntentMutation::Observe {
                    terminals: vec![live_entry(replacement)],
                    agents: inventory,
                    allowed_sessions: BTreeSet::from([session]),
                })
                .unwrap()
                .targets,
            [] as [AgentTabTargetProjection; 0]
        );
        intent.apply(AgentTabIntentMutation::Reopen { continuation });
        assert!(!intent.dismissed.contains(&continuation));
    }

    #[test]
    fn resumable_slot_and_inventory_absence_never_collect_intent() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let worktree = WorktreeId::new();
        let continuation = AgentContinuationRef::new();
        let old = terminal(workspace, Some(session), worktree);
        let runtime_id = AgentRuntimeId::new();
        let mut intent = AgentTabIntent::empty(workspace);
        intent.upsert(Some(session), continuation, old.clone(), true);
        intent.dismissed.insert(continuation);
        let target = AgentResumeTarget {
            continuation,
            source: AgentResumeSourceId::new(),
            workspace_id: workspace,
            session_id: Some(session),
            worktree_id: worktree,
            runtime_id,
            adapter_revision: 1,
        };
        let interrupted = AgentInventory {
            workspace_id: workspace,
            runtimes: vec![AgentRuntimeInventoryItem {
                integration: None,
                reported_phase: None,
                operation_id: None,
                agent_id: None,
                launch_provenance: None,
                runtime: AgentRuntimeRef::new(runtime_id, old, Some(session)).unwrap(),
                continuation,
                state: AgentRuntimeInventoryState::Interrupted,
                resumed_from: None,
            }],
            resumable: vec![AgentResumableInventoryItem {
                runtime_id,
                target: Some(target),
                available: true,
                reason: ProviderResumeReason::ExplicitResumeAvailable,
                provider: Some(usagi_core::domain::agent::ProviderKind::Claude),
                last_known_phase: None,
            }],
        };
        assert_eq!(
            intent
                .reconcile(&[], &interrupted, &BTreeSet::from([session]))
                .targets,
            [] as [AgentTabTargetProjection; 0]
        );
        assert_eq!(intent.targets[0].tabs.len(), 1);
        assert!(intent.dismissed.contains(&continuation));

        let absent = AgentInventory {
            workspace_id: workspace,
            runtimes: Vec::new(),
            resumable: Vec::new(),
        };
        intent.reconcile(&[], &absent, &BTreeSet::from([session]));
        assert_eq!(intent.targets[0].tabs.len(), 1);
        assert!(intent.dismissed.contains(&continuation));
    }

    #[test]
    fn inventory_absence_does_not_erase_saved_selection() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let worktree = WorktreeId::new();
        let continuation = AgentContinuationRef::new();
        let saved = terminal(workspace, Some(session), worktree);
        let mut intent = AgentTabIntent::empty(workspace);
        intent.upsert(Some(session), continuation, saved, true);

        let absent = AgentInventory {
            workspace_id: workspace,
            runtimes: Vec::new(),
            resumable: Vec::new(),
        };
        assert_eq!(
            intent
                .reconcile(&[], &absent, &BTreeSet::from([session]))
                .targets,
            [] as [AgentTabTargetProjection; 0]
        );
        assert_eq!(intent.targets[0].selected, Some(continuation));
    }

    #[test]
    fn generic_selection_stays_none_and_generation_mismatch_never_replaces_saved_ref() {
        let workspace = WorkspaceId::new();
        let worktree = WorktreeId::new();
        let first = AgentContinuationRef::new();
        let second = AgentContinuationRef::new();
        let saved = terminal(workspace, None, worktree);
        let other = terminal(workspace, None, worktree);
        let mut wrong_generation = saved.clone();
        wrong_generation.daemon_generation = DaemonGeneration::new();
        wrong_generation.terminal_id = TerminalId::new();
        let mut intent = AgentTabIntent::empty(workspace);
        intent.upsert(None, first, saved.clone(), false);
        intent.upsert(None, second, other.clone(), false);

        let projection = intent.reconcile(
            &[
                live_entry(wrong_generation.clone()),
                live_entry(other.clone()),
            ],
            &AgentInventory {
                workspace_id: workspace,
                runtimes: vec![
                    runtime(first, &wrong_generation, AgentRuntimeInventoryState::Live),
                    runtime(second, &other, AgentRuntimeInventoryState::Live),
                ],
                resumable: Vec::new(),
            },
            &BTreeSet::new(),
        );

        assert_eq!(intent.targets[0].selected, None);
        assert!(intent.targets[0].tabs[0].terminal.fences(&saved));
        assert_eq!(projection.targets[0].selected, None);
        assert_eq!(projection.targets[0].tabs.len(), 1);
        assert_eq!(projection.targets[0].tabs[0].continuation, second);

        let _ = intent.apply(AgentTabIntentMutation::Dismiss {
            continuation: second,
        });
        assert_eq!(intent.targets[0].selected, None);
    }

    #[test]
    fn reconciliation_drops_a_duplicate_claim_and_repairs_an_unknown_selection() {
        let workspace = WorkspaceId::new();
        let first_session = SessionId::new();
        let second_session = SessionId::new();
        let continuation = AgentContinuationRef::new();
        let fallback = AgentContinuationRef::new();
        let first_terminal = terminal(workspace, Some(first_session), WorktreeId::new());
        let second_terminal = terminal(workspace, Some(second_session), WorktreeId::new());
        let fallback_terminal = terminal(workspace, Some(second_session), WorktreeId::new());
        let mut intent = AgentTabIntent::empty(workspace);
        intent.targets = vec![
            AgentTabTargetIntent {
                session_id: Some(first_session),
                tabs: vec![AgentTabSlotIntent {
                    continuation,
                    terminal: first_terminal.clone(),
                }],
                selected: Some(continuation),
            },
            AgentTabTargetIntent {
                session_id: Some(second_session),
                tabs: vec![
                    AgentTabSlotIntent {
                        continuation,
                        terminal: second_terminal.clone(),
                    },
                    AgentTabSlotIntent {
                        continuation: fallback,
                        terminal: fallback_terminal.clone(),
                    },
                ],
                selected: Some(AgentContinuationRef::new()),
            },
        ];
        let inventory = AgentInventory {
            workspace_id: workspace,
            runtimes: vec![
                runtime(
                    continuation,
                    &first_terminal,
                    AgentRuntimeInventoryState::Live,
                ),
                runtime(
                    continuation,
                    &second_terminal,
                    AgentRuntimeInventoryState::Live,
                ),
                runtime(
                    fallback,
                    &fallback_terminal,
                    AgentRuntimeInventoryState::Live,
                ),
            ],
            resumable: Vec::new(),
        };

        let projection = intent.reconcile(
            &[
                live_entry(first_terminal),
                live_entry(second_terminal),
                live_entry(fallback_terminal),
            ],
            &inventory,
            &BTreeSet::from([first_session, second_session]),
        );

        assert_eq!(intent.targets[0].tabs.len(), 1);
        assert_eq!(intent.targets[1].tabs.len(), 1);
        assert_eq!(intent.targets[1].tabs[0].continuation, fallback);
        assert_eq!(projection.targets[1].selected, Some(fallback));
    }

    #[test]
    fn removed_session_drops_only_its_slots_and_dismissals_atomically() {
        let workspace = WorkspaceId::new();
        let removed_session = SessionId::new();
        let root_worktree = WorktreeId::new();
        let session_worktree = WorktreeId::new();
        let root_live = AgentContinuationRef::new();
        let root_dismissed = AgentContinuationRef::new();
        let session_live = AgentContinuationRef::new();
        let session_dismissed = AgentContinuationRef::new();
        let root_live_terminal = terminal(workspace, None, root_worktree);
        let root_dismissed_terminal = terminal(workspace, None, root_worktree);
        let removed_live_terminal = terminal(workspace, Some(removed_session), session_worktree);
        let removed_dismissed_terminal =
            terminal(workspace, Some(removed_session), session_worktree);
        let mut intent = AgentTabIntent::empty(workspace);
        intent.upsert(None, root_live, root_live_terminal.clone(), true);
        intent.upsert(None, root_dismissed, root_dismissed_terminal.clone(), false);
        intent.upsert(
            Some(removed_session),
            session_live,
            removed_live_terminal,
            true,
        );
        intent.upsert(
            Some(removed_session),
            session_dismissed,
            removed_dismissed_terminal,
            false,
        );
        intent.apply(AgentTabIntentMutation::Dismiss {
            continuation: root_dismissed,
        });
        intent.apply(AgentTabIntentMutation::Dismiss {
            continuation: session_dismissed,
        });
        let removed = intent
            .targets
            .iter()
            .find(|target| target.session_id == Some(removed_session))
            .unwrap();
        assert_eq!(removed.selected, Some(session_live));
        assert!(intent.dismissed.contains(&session_dismissed));

        let inventory = AgentInventory {
            workspace_id: workspace,
            runtimes: vec![
                runtime(
                    root_live,
                    &root_live_terminal,
                    AgentRuntimeInventoryState::Live,
                ),
                runtime(
                    root_dismissed,
                    &root_dismissed_terminal,
                    AgentRuntimeInventoryState::Live,
                ),
            ],
            resumable: Vec::new(),
        };
        let projection = intent.reconcile(
            &[
                live_entry(root_live_terminal),
                live_entry(root_dismissed_terminal),
            ],
            &inventory,
            &BTreeSet::new(),
        );

        assert_eq!(intent.targets.len(), 1);
        assert_eq!(intent.targets[0].session_id, None);
        assert_eq!(intent.dismissed, BTreeSet::from([root_dismissed]));
        assert_eq!(projection.targets.len(), 1);
        assert_eq!(projection.targets[0].selected, Some(root_live));
        assert_eq!(projection.targets[0].tabs.len(), 1);
        assert_eq!(projection.targets[0].tabs[0].continuation, root_live);
        assert_eq!(intent.validate(workspace), Ok(()));
    }

    #[test]
    fn reorder_of_unknown_target_does_not_create_an_empty_target() {
        let workspace = WorkspaceId::new();
        let mut intent = AgentTabIntent::empty(workspace);
        intent.apply(AgentTabIntentMutation::Reorder {
            session_id: Some(SessionId::new()),
            continuations: vec![AgentContinuationRef::new()],
        });
        assert_eq!(intent.targets, [] as [AgentTabTargetIntent; 0]);
        assert_eq!(intent.validate(workspace), Ok(()));
    }

    #[test]
    fn repaired_selection_uses_first_available_tab_when_no_selection_is_saved() {
        let workspace = WorkspaceId::new();
        let continuation = AgentContinuationRef::new();
        let target = AgentTabTargetIntent {
            session_id: None,
            tabs: vec![AgentTabSlotIntent {
                continuation,
                terminal: terminal(workspace, None, WorktreeId::new()),
            }],
            selected: None,
        };

        assert_eq!(
            repaired_selection(&target, &BTreeSet::new(), &|_| true),
            Some(continuation)
        );
    }

    #[test]
    fn unknown_selection_and_dismissal_are_inert_and_errors_are_safe() {
        let workspace = WorkspaceId::new();
        let mut intent = AgentTabIntent::empty(workspace);
        intent.apply(AgentTabIntentMutation::Select {
            session_id: Some(SessionId::new()),
            continuation: Some(AgentContinuationRef::new()),
        });
        intent.apply(AgentTabIntentMutation::Dismiss {
            continuation: AgentContinuationRef::new(),
        });
        assert_eq!(intent.targets, [] as [AgentTabTargetIntent; 0]);
        assert!(intent.dismissed.is_empty());
        assert_eq!(intent.validate(workspace), Ok(()));

        let workspace_text = workspace.as_str();
        for error in [
            AgentTabIntentError::Unavailable,
            AgentTabIntentError::ReadOnlySchema,
            AgentTabIntentError::ConcurrentChange,
            AgentTabIntentError::InvalidMutation,
        ] {
            assert_ne!(error.safe_message(), "");
            assert!(!error.safe_message().contains(&workspace_text));
        }
        assert_eq!(
            AgentTabIntentError::from(AgentTabIntentMutationError::Unavailable),
            AgentTabIntentError::Unavailable
        );
        assert_eq!(
            AgentTabIntentError::from(AgentTabIntentMutationError::InvalidMutation),
            AgentTabIntentError::InvalidMutation
        );
    }

    #[test]
    fn validation_rejects_every_persisted_shape_violation() {
        let workspace = WorkspaceId::new();
        let continuation = AgentContinuationRef::new();
        let terminal = terminal(workspace, None, WorktreeId::new());
        let mut valid = AgentTabIntent::empty(workspace);
        valid.upsert(None, continuation, terminal.clone(), true);

        let mut unsupported = valid.clone();
        unsupported.schema += 1;
        assert_eq!(
            unsupported.validate(workspace),
            Err(IntentValidationError::UnsupportedSchema)
        );
        assert_eq!(
            valid.validate(WorkspaceId::new()),
            Err(IntentValidationError::WorkspaceMismatch)
        );

        let mut duplicate_target = valid.clone();
        duplicate_target.targets.push(valid.targets[0].clone());
        assert_eq!(
            duplicate_target.validate(workspace),
            Err(IntentValidationError::DuplicateTarget)
        );

        let mut bad_scope = valid.clone();
        bad_scope.targets[0].tabs[0].terminal.session_id = Some(SessionId::new());
        assert_eq!(
            bad_scope.validate(workspace),
            Err(IntentValidationError::ScopeMismatch)
        );

        let mut duplicate_continuation = valid.clone();
        let mut duplicate_terminal = terminal;
        duplicate_terminal.terminal_id = TerminalId::new();
        duplicate_continuation.targets[0]
            .tabs
            .push(AgentTabSlotIntent {
                continuation,
                terminal: duplicate_terminal,
            });
        assert_eq!(
            duplicate_continuation.validate(workspace),
            Err(IntentValidationError::DuplicateContinuation)
        );

        let mut invalid_selection = valid.clone();
        invalid_selection.targets[0].selected = Some(AgentContinuationRef::new());
        assert_eq!(
            invalid_selection.validate(workspace),
            Err(IntentValidationError::InvalidSelection)
        );
        let mut invalid_dismissal = valid;
        invalid_dismissal
            .dismissed
            .insert(AgentContinuationRef::new());
        assert_eq!(
            invalid_dismissal.validate(workspace),
            Err(IntentValidationError::InvalidDismissal)
        );
    }

    #[test]
    fn exact_trusted_draining_ref_survives_generation_difference_and_bad_scope_is_ignored() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let worktree = WorktreeId::new();
        let continuation = AgentContinuationRef::new();
        let draining = terminal(workspace, Some(session), worktree);
        let mut intent = AgentTabIntent::empty(workspace);
        intent.upsert(Some(session), continuation, draining.clone(), true);
        let inventory = AgentInventory {
            workspace_id: workspace,
            runtimes: vec![runtime(
                continuation,
                &draining,
                AgentRuntimeInventoryState::Live,
            )],
            resumable: Vec::new(),
        };
        assert_eq!(
            intent
                .reconcile(
                    &[live_entry(draining)],
                    &inventory,
                    &BTreeSet::from([session]),
                )
                .targets[0]
                .tabs
                .len(),
            1
        );

        let wrong = AgentInventory {
            workspace_id: WorkspaceId::new(),
            ..inventory
        };
        let before = intent.clone();
        assert_eq!(
            intent
                .reconcile(&[], &wrong, &BTreeSet::from([session]))
                .targets,
            [] as [AgentTabTargetProjection; 0]
        );
        assert_eq!(intent, before);
    }

    #[test]
    fn stable_mutations_preserve_omitted_tabs_and_do_not_store_provider_material() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let worktree = WorktreeId::new();
        let first = AgentContinuationRef::new();
        let second = AgentContinuationRef::new();
        let mut intent = AgentTabIntent::empty(workspace);
        intent.apply(AgentTabIntentMutation::Upsert {
            session_id: Some(session),
            continuation: first,
            terminal: terminal(workspace, Some(session), worktree),
            select: false,
        });
        intent.apply(AgentTabIntentMutation::Upsert {
            session_id: Some(session),
            continuation: second,
            terminal: terminal(workspace, Some(session), worktree),
            select: true,
        });
        intent.apply(AgentTabIntentMutation::Reorder {
            session_id: Some(session),
            continuations: vec![second, AgentContinuationRef::new()],
        });
        intent.apply(AgentTabIntentMutation::Select {
            session_id: Some(session),
            continuation: None,
        });
        assert_eq!(
            intent.targets[0]
                .tabs
                .iter()
                .map(|slot| slot.continuation)
                .collect::<Vec<_>>(),
            [second, first]
        );
        assert_eq!(intent.targets[0].selected, None);
        let encoded = serde_json::to_string(&intent).unwrap();
        for forbidden in ["provider", "argv", "environment", "transcript", "output"] {
            assert!(!encoded.contains(forbidden));
        }
    }

    #[test]
    fn discovery_orders_by_continuation_and_picks_the_first_complete_terminal_ref() {
        const LOW: &str = "9fffffff-ffff-4fff-bfff-ffffffffffff";
        const HIGH: &str = "a0000000-0000-4000-8000-000000000000";
        let workspace = WorkspaceId::new();
        let first = AgentContinuationRef::parse(LOW).unwrap();
        let second = AgentContinuationRef::parse(HIGH).unwrap();
        let mut chosen = terminal(workspace, None, WorktreeId::parse(LOW).unwrap());
        chosen.daemon_generation = DaemonGeneration::parse(HIGH).unwrap();
        let other_worktree = TerminalRef {
            worktree_id: WorktreeId::parse(HIGH).unwrap(),
            ..chosen.clone()
        };
        // The second continuation has the earliest terminal in the whole inventory.
        let earlier = TerminalRef {
            daemon_generation: DaemonGeneration::parse(LOW).unwrap(),
            ..chosen.clone()
        };
        let agents = AgentInventory {
            workspace_id: workspace,
            runtimes: vec![
                runtime(second, &earlier, AgentRuntimeInventoryState::Live),
                runtime(first, &other_worktree, AgentRuntimeInventoryState::Live),
                runtime(first, &chosen, AgentRuntimeInventoryState::Live),
            ],
            resumable: Vec::new(),
        };
        let entries = [other_worktree, earlier.clone(), chosen.clone()].map(live_entry);
        let projection =
            AgentTabIntent::empty(workspace).reconcile(&entries, &agents, &BTreeSet::new());
        assert_eq!(
            projection.targets[0].tabs,
            [
                AgentTabSlotIntent {
                    continuation: first,
                    terminal: chosen
                },
                AgentTabSlotIntent {
                    continuation: second,
                    terminal: earlier
                },
            ]
        );
    }

    #[test]
    fn inventory_only_discovery_sorts_root_and_managed_scopes_deterministically() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let root_continuation = AgentContinuationRef::new();
        let session_continuation = AgentContinuationRef::new();
        let root_terminal = terminal(workspace, None, WorktreeId::new());
        let session_terminal = terminal(workspace, Some(session), WorktreeId::new());
        let inventory = AgentInventory {
            workspace_id: workspace,
            runtimes: vec![
                runtime(
                    session_continuation,
                    &session_terminal,
                    AgentRuntimeInventoryState::Live,
                ),
                runtime(
                    root_continuation,
                    &root_terminal,
                    AgentRuntimeInventoryState::Live,
                ),
            ],
            resumable: Vec::new(),
        };
        let mut intent = AgentTabIntent::empty(workspace);
        let projection = intent.reconcile(
            &[live_entry(session_terminal), live_entry(root_terminal)],
            &inventory,
            &BTreeSet::from([session]),
        );

        assert_eq!(
            projection
                .targets
                .iter()
                .map(|target| target.session_id)
                .collect::<Vec<_>>(),
            [None, Some(session)]
        );
    }
}
