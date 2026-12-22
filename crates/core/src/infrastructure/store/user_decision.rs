//! Atomic durable decisions and their explicitly acknowledged outbox.
//!
//! A resolve changes the decision and appends its delivery in one replaced JSON
//! document under one lock. The authenticated caller polls the durable decision,
//! and acknowledges receipt in a separate authenticated operation.

#![allow(clippy::missing_errors_doc)] // Store IO errors follow the shared store contract.

mod capacity;
#[cfg(test)]
mod inbox;
mod page;
#[cfg(test)]
mod regression;
pub mod wire;
pub use page::{UserDecisionPageError, UserDecisionScope};

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs::File,
    io::Read as _,
    path::{Path, PathBuf},
};

use crate::{
    domain::{
        agent::CallerRef,
        id::{UserDecisionId, WorkspaceId},
        user_decision::{
            UserDecision, UserDecisionAnswer, UserDecisionError, UserDecisionOwner,
            UserDecisionStatus,
        },
    },
    infrastructure::persistence::{json_file, store_lock::StoreLock},
};

const FILE: &str = "user-decisions.json";

/// Normal admission budget, including reserved terminal growth.
///
/// Count limits alone do not bound caller-controlled prompt and answer bytes.
/// Four MiB bounds ordinary state; legacy recovery has a finite extra reserve.
/// This leaves room for the
/// maximum ordinary pending backlog when requests are much smaller than their
/// individual field ceilings.
const MAX_SERIALIZED_BYTES: usize = 4 * 1024 * 1024;

/// How many resolved / cancelled / expired decisions are kept.
///
/// Every mutation rewrites this whole document, so an unbounded history makes
/// each decision cost more than the last, and a long-lived daemon pays that
/// forever. Terminal records are kept to answer recent retries; an idempotency
/// key that arrives after eviction is refused from a fixed-size tombstone rather
/// than silently creating a second human question.
const TERMINAL_RETENTION: usize = 256;

/// Recent terminal decisions retained during ordinary completion mutations.
///
/// New admission and legacy recovery may reclaim this history when needed to
/// fit the byte budget. Tombstones still prevent a duplicate human question.
const MIN_TERMINAL_RETENTION: usize = 32;

/// How many unanswered decisions one workspace may hold at once.
///
/// Pending records are never evicted, so this is the bound that has to refuse
/// rather than drop. It is per workspace so one busy workspace cannot starve the
/// others of the ability to ask a question.
const PENDING_LIMIT: usize = 128;

/// Hard ceiling across the daemon-wide document.
///
/// Workspaces may be retired and newly adopted without bound over the daemon's
/// lifetime, so a per-workspace ceiling alone does not bound this shared file.
const GLOBAL_PENDING_LIMIT: usize = PENDING_LIMIT * 2;

/// A fixed-size probabilistic set remembers evicted idempotency keys forever.
/// False positives fail closed with `IdempotencyExpired`; there are no false
/// negatives, and the durable metadata never grows with daemon lifetime.
const TOMBSTONE_WORDS: usize = 512;
const TOMBSTONE_HASHES: u64 = 4;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserDecisionResolvedEvent {
    pub decision_id: UserDecisionId,
    pub recipient: CallerRef,
    pub answer: UserDecisionAnswer,
    pub created_at: DateTime<Utc>,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct State {
    decisions: Vec<UserDecision>,
    events: Vec<UserDecisionResolvedEvent>,
    #[serde(default)]
    expired_idempotency: KeyTombstones,
    /// Bounded, shrinking headroom for pending records admitted by older versions.
    #[serde(default)]
    recovery_bytes: usize,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct KeyTombstones {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    words: Vec<u64>,
}

#[derive(Clone, Copy)]
struct StoreLimits {
    max_serialized_bytes: usize,
    terminal_retention: usize,
    minimum_terminal_retention: usize,
    pending_per_workspace: usize,
    pending_global: usize,
}

impl Default for StoreLimits {
    fn default() -> Self {
        Self {
            max_serialized_bytes: MAX_SERIALIZED_BYTES,
            terminal_retention: TERMINAL_RETENTION,
            minimum_terminal_retention: MIN_TERMINAL_RETENTION,
            pending_per_workspace: PENDING_LIMIT,
            pending_global: GLOBAL_PENDING_LIMIT,
        }
    }
}
pub struct UserDecisionStore {
    dir: PathBuf,
    limits: StoreLimits,
}

impl KeyTombstones {
    fn bit(owner: &UserDecisionOwner, key: &str, seed: u64) -> usize {
        let mut hash = 0xcbf2_9ce4_8422_2325_u64 ^ seed.wrapping_mul(0x9e37_79b9_7f4a_7c15);
        let owner_session = owner
            .session_id
            .map_or_else(|| "-".into(), |id| id.as_str());
        let caller_session = owner
            .caller
            .session_id
            .map_or_else(|| "-".into(), |id| id.as_str());
        let parts = [
            owner.workspace_id.as_str(),
            owner_session,
            caller_session,
            owner.caller.agent_id.as_str(),
            owner.run_id.as_str(),
            key.into(),
        ];
        for part in parts {
            for byte in part.bytes() {
                hash ^= u64::from(byte);
                hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
            }
            hash ^= 0xff;
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        usize::try_from(hash % (TOMBSTONE_WORDS as u64 * 64)).expect("bit index fits")
    }

    fn contains(&self, owner: &UserDecisionOwner, key: &str) -> bool {
        self.words.len() == TOMBSTONE_WORDS
            && (0..TOMBSTONE_HASHES).all(|seed| {
                let bit = Self::bit(owner, key, seed);
                self.words[bit / 64] & (1_u64 << (bit % 64)) != 0
            })
    }

    fn insert(&mut self, owner: &UserDecisionOwner, key: &str) {
        self.words.resize(TOMBSTONE_WORDS, 0);
        self.words.truncate(TOMBSTONE_WORDS);
        for seed in 0..TOMBSTONE_HASHES {
            let bit = Self::bit(owner, key, seed);
            self.words[bit / 64] |= 1_u64 << (bit % 64);
        }
    }

    fn valid(&self) -> bool {
        self.words.is_empty() || self.words.len() == TOMBSTONE_WORDS
    }
}

impl UserDecisionStore {
    #[must_use]
    pub fn new(dir: impl AsRef<Path>) -> Self {
        Self {
            dir: dir.as_ref().into(),
            limits: StoreLimits::default(),
        }
    }
    #[cfg(test)]
    fn with_limits(dir: impl AsRef<Path>, limits: StoreLimits) -> Self {
        Self {
            dir: dir.as_ref().into(),
            limits,
        }
    }
    #[must_use]
    pub fn path(&self) -> PathBuf {
        self.dir.join(FILE)
    }
    /// Offline unregistration removes the workspace's answers together with
    /// their questions. The shared idempotency filter cannot be split by owner.
    pub fn forget_workspace(&self, workspace: WorkspaceId) -> Result<()> {
        let _lock = StoreLock::acquire(&self.dir)?;
        let mut state = self.load()?;
        let mut removed = std::collections::BTreeSet::new();
        state.decisions.retain(|decision| {
            if decision.owner.workspace_id == workspace {
                removed.insert(decision.decision_id);
                return false;
            }
            true
        });
        if removed.is_empty() {
            return Ok(());
        }
        anyhow::ensure!(
            !state
                .decisions
                .iter()
                .any(|item| removed.contains(&item.decision_id)),
            "decision ID belongs to more than one workspace"
        );
        state
            .events
            .retain(|event| !removed.contains(&event.decision_id));
        // General retention could evict unrelated decisions. Only remove the
        // rows above, which cannot increase this validated document's charge.
        json_file::write_atomic(&self.dir, &self.path(), &state)
    }

    pub fn get(&self, workspace: WorkspaceId, id: UserDecisionId) -> Result<Option<UserDecision>> {
        Ok(self
            .load()?
            .decisions
            .into_iter()
            .find(|item| item.decision_id == id && item.owner.workspace_id == workspace))
    }
    pub fn pending(&self, workspace: WorkspaceId) -> Result<Vec<UserDecision>> {
        Ok(self
            .pending_all()?
            .into_iter()
            .filter(|item| item.owner.workspace_id == workspace)
            .collect())
    }
    /// Human-facing pending inventory across the daemon's workspaces. Agent
    /// callers must continue using their authenticated workspace/owner scope.
    pub fn pending_all(&self) -> Result<Vec<UserDecision>> {
        Ok(self
            .load()?
            .decisions
            .into_iter()
            .filter(|item| item.status == UserDecisionStatus::Pending)
            .collect())
    }
    /// Observe one page after applying the caller's authenticated scope. Both
    /// revision and offsets describe only that scope's pending snapshot. The
    /// caller subtracts transport envelope overhead from the page budget.
    pub fn pending_page(
        &self,
        scope: UserDecisionScope<'_>,
        cursor: Option<&crate::infrastructure::ipc::UserDecisionCursor>,
        max_page_bytes: usize,
    ) -> Result<Result<crate::infrastructure::ipc::UserDecisionPage, UserDecisionPageError>> {
        self.scoped_page(scope, cursor, max_page_bytes, false)
    }

    /// Recover outstanding questions and answers whose receipt has not been
    /// acknowledged, including when the creation response (and ID) was lost.
    pub fn inbox_page(
        &self,
        scope: UserDecisionScope<'_>,
        cursor: Option<&crate::infrastructure::ipc::UserDecisionCursor>,
        max_page_bytes: usize,
    ) -> Result<Result<crate::infrastructure::ipc::UserDecisionPage, UserDecisionPageError>> {
        self.scoped_page(scope, cursor, max_page_bytes, true)
    }

    fn scoped_page(
        &self,
        scope: UserDecisionScope<'_>,
        cursor: Option<&crate::infrastructure::ipc::UserDecisionCursor>,
        max_page_bytes: usize,
        include_answers: bool,
    ) -> Result<Result<crate::infrastructure::ipc::UserDecisionPage, UserDecisionPageError>> {
        let state = self.load()?;
        let waiting: std::collections::BTreeSet<_> =
            state.events.iter().map(|event| event.decision_id).collect();
        let decisions = state
            .decisions
            .into_iter()
            .filter(|decision| {
                decision.status == UserDecisionStatus::Pending
                    || (include_answers
                        && decision.status == UserDecisionStatus::Resolved
                        && waiting.contains(&decision.decision_id))
            })
            .filter(|decision| match scope {
                UserDecisionScope::All => true,
                UserDecisionScope::Workspace(workspace) => decision.owner.workspace_id == workspace,
                UserDecisionScope::Owners(owners) => owners.contains(&decision.owner),
            })
            .collect();
        page::pending_page(decisions, cursor, max_page_bytes)
    }

    /// Explicit human disposal of a reviewed, undelivered answer. Removing its
    /// record and outbox together releases capacity without claiming delivery
    /// to the agent. Keys remain tombstoned so a retry cannot ask again.
    pub fn discard_answer(
        &self,
        workspace: WorkspaceId,
        id: UserDecisionId,
    ) -> Result<Result<(), UserDecisionError>> {
        self.mutate_decision(|state| {
            let index = state
                .decisions
                .iter()
                .position(|decision| {
                    decision.decision_id == id
                        && decision.owner.workspace_id == workspace
                        && decision.status == UserDecisionStatus::Resolved
                })
                .ok_or(UserDecisionError::Terminal)?;
            if !state.events.iter().any(|event| event.decision_id == id) {
                return Err(UserDecisionError::Terminal);
            }
            let decision = state.decisions.remove(index);
            state.events.retain(|event| event.decision_id != id);
            if let Some(key) = decision.idempotency_key {
                state.expired_idempotency.insert(&decision.owner, &key);
            }
            Ok(())
        })
    }
    /// Marks every due pending decision terminal. Expiry deliberately produces
    /// no delivery event: an answer must never be invented for a timed-out
    /// caller.
    pub fn expire_due(&self, now: DateTime<Utc>) -> Result<Vec<UserDecisionId>> {
        // Nothing due is the overwhelmingly common case for a maintenance tick.
        // Deciding that from a lock-free read keeps an idle daemon from taking
        // the store lock and fsyncing a document it would not change. The read is
        // consistent because every write replaces the file atomically, and the
        // authoritative decision is still made under the lock below.
        self.expire_due_in(&self.load()?, now)
    }

    /// Take one atomic snapshot for the daemon tick. Only a question ID and its
    /// conversation owner are needed to notify the chat about an unread answer.
    pub fn maintain(
        &self,
        now: DateTime<Utc>,
    ) -> Result<BTreeMap<UserDecisionId, UserDecisionOwner>> {
        let state = self.load()?;
        self.expire_due_in(&state, now)?;
        let unread: std::collections::BTreeSet<_> = state
            .events
            .into_iter()
            .map(|event| event.decision_id)
            .collect();
        Ok(state
            .decisions
            .into_iter()
            .filter(|decision| {
                decision.status == UserDecisionStatus::Resolved
                    && unread.contains(&decision.decision_id)
            })
            .map(|decision| (decision.decision_id, decision.owner))
            .collect())
    }

    fn expire_due_in(&self, state: &State, now: DateTime<Utc>) -> Result<Vec<UserDecisionId>> {
        if !state
            .decisions
            .iter()
            .any(|decision| Self::is_due(decision, now))
        {
            return Ok(Vec::new());
        }
        self.mutate(|state| {
            let mut expired = Vec::new();
            for decision in &mut state.decisions {
                if Self::is_due(decision, now) {
                    decision.status = UserDecisionStatus::Expired;
                    decision.resolved_at = Some(now);
                    expired.push(decision.decision_id);
                }
            }
            expired
        })
    }
    pub fn events(&self) -> Result<Vec<UserDecisionResolvedEvent>> {
        Ok(self.load()?.events)
    }
    /// Acknowledges one validated terminal observation. Repeated
    /// acknowledgements are a safe no-op, which makes reconnect recovery
    /// idempotent.
    pub fn ack_event(&self, id: UserDecisionId) -> Result<bool> {
        self.mutate(|state| {
            let Some(index) = state
                .events
                .iter()
                .position(|event| event.decision_id == id)
            else {
                return false;
            };
            state.events.remove(index);
            true
        })
    }
    pub fn create(
        &self,
        decision: UserDecision,
    ) -> Result<Result<UserDecision, UserDecisionError>> {
        self.create_inner(decision, false, &[])
    }

    /// Apply the daemon's default deadline once, anchored to the original
    /// creation time even when a caller retries after reconnecting.
    pub fn create_with_default_expiry(
        &self,
        decision: UserDecision,
    ) -> Result<Result<UserDecision, UserDecisionError>> {
        let default_expiry = decision.expires_at.is_none();
        self.create_inner(decision, default_expiry, &[])
    }

    /// Replay a decision from the authenticated exact conversation, including
    /// legacy runs that created decisions under different immutable owners.
    /// Owners are ordered newest-first. A retained or expired key on the first
    /// matching owner wins; a conflicting request never falls through to an
    /// older owner's answer. Selection and creation share the same store lock.
    pub fn create_with_default_expiry_for_owners(
        &self,
        decision: UserDecision,
        owners: &[UserDecisionOwner],
    ) -> Result<Result<UserDecision, UserDecisionError>> {
        if owners.first() != Some(&decision.owner)
            || owners.iter().any(|owner| {
                owner.workspace_id != decision.owner.workspace_id
                    || owner.session_id != decision.owner.session_id
            })
        {
            return Ok(Err(UserDecisionError::InvalidRequest));
        }
        let default_expiry = decision.expires_at.is_none();
        self.create_inner(decision, default_expiry, owners)
    }

    fn create_inner(
        &self,
        mut decision: UserDecision,
        default_expiry: bool,
        inherited_owners: &[UserDecisionOwner],
    ) -> Result<Result<UserDecision, UserDecisionError>> {
        self.mutate_decision(|state| {
            if let Some(key) = &decision.idempotency_key
                && let Some(owner) = inherited_owners.iter().find(|owner| {
                    state.decisions.iter().any(|item| {
                        &item.owner == *owner && item.idempotency_key.as_ref() == Some(key)
                    }) || state.expired_idempotency.contains(owner, key)
                })
            {
                decision.owner = owner.clone();
            }
            if let Some(key) = &decision.idempotency_key
                && let Some(existing) = state.decisions.iter().find(|item| {
                    item.owner == decision.owner && item.idempotency_key.as_ref() == Some(key)
                })
            {
                if default_expiry {
                    decision.expires_at = existing
                        .created_at
                        .checked_add_signed(chrono::Duration::hours(24));
                }
                return if same_request(existing, &decision) {
                    Ok(existing.clone())
                } else {
                    Err(UserDecisionError::IdempotencyConflict)
                };
            }
            if let Some(key) = &decision.idempotency_key
                && state.expired_idempotency.contains(&decision.owner, key)
            {
                return Err(UserDecisionError::IdempotencyExpired);
            }
            // A retry is compared with its durable request above. Only a new
            // admission interprets the deadline relative to this call's clock.
            decision.validate_request()?;
            if default_expiry {
                decision.expires_at = decision
                    .created_at
                    .checked_add_signed(chrono::Duration::hours(24));
            }
            // Admission is charged before the record exists, so a refusal
            // leaves the store byte-for-byte as it was.
            let all_pending = state
                .decisions
                .iter()
                .filter(|item| item.status == UserDecisionStatus::Pending)
                .count();
            if all_pending >= self.limits.pending_global {
                return Err(UserDecisionError::PendingLimitReached);
            }
            let pending = state
                .decisions
                .iter()
                .filter(|item| {
                    item.owner.workspace_id == decision.owner.workspace_id
                        && item.status == UserDecisionStatus::Pending
                })
                .count();
            if pending >= self.limits.pending_per_workspace {
                return Err(UserDecisionError::PendingLimitReached);
            }
            if wire::record_bytes(&decision) + capacity::answer_bound(&decision)
                > wire::MAX_RECORD_BYTES
            {
                return Err(UserDecisionError::InvalidRequest);
            }
            state.decisions.push(decision.clone());
            // Recovery headroom may finish old questions, never admit new ones.
            let recovery = state.recovery_bytes;
            state.recovery_bytes = 0;
            // Completed history must not permanently block fresh questions.
            // Pending records and unacknowledged answers remain protected;
            // reclaimed keys become tombstones before this admission commits.
            let admission_limits = StoreLimits {
                minimum_terminal_retention: 0,
                ..self.limits
            };
            if !compact_bounded(state, admission_limits)
                .expect("decision state is JSON serializable")
            {
                return Err(UserDecisionError::CapacityReached);
            }
            state.recovery_bytes = recovery;
            Ok(decision)
        })
    }
    pub fn resolve(
        &self,
        workspace: WorkspaceId,
        id: UserDecisionId,
        answer: UserDecisionAnswer,
        now: DateTime<Utc>,
    ) -> Result<Result<UserDecision, UserDecisionError>> {
        if let Err(error) = answer.validate_resource_policy() {
            return Ok(Err(error));
        }
        self.mutate_decision(|state| {
            let Some(item) = state
                .decisions
                .iter_mut()
                .find(|item| item.decision_id == id && item.owner.workspace_id == workspace)
            else {
                return Err(UserDecisionError::Terminal);
            };
            item.validate_answer(&answer, now)?;
            item.status = UserDecisionStatus::Resolved;
            item.answer = Some(answer.clone());
            item.resolved_at = Some(now);
            state.events.push(UserDecisionResolvedEvent {
                decision_id: id,
                recipient: item.owner.caller.clone(),
                answer,
                created_at: now,
            });
            Ok(item.clone())
        })
    }
    pub fn terminal(
        &self,
        workspace: WorkspaceId,
        id: UserDecisionId,
        status: UserDecisionStatus,
        now: DateTime<Utc>,
    ) -> Result<Result<UserDecision, UserDecisionError>> {
        self.mutate_decision(|state| {
            let Some(item) = state
                .decisions
                .iter_mut()
                .find(|item| item.decision_id == id && item.owner.workspace_id == workspace)
            else {
                return Err(UserDecisionError::Terminal);
            };
            if item.status != UserDecisionStatus::Pending {
                return Err(UserDecisionError::Terminal);
            }
            item.status = status;
            item.resolved_at = Some(now);
            Ok(item.clone())
        })
    }
    fn is_due(decision: &UserDecision, now: DateTime<Utc>) -> bool {
        decision.status == UserDecisionStatus::Pending
            && decision.expires_at.is_some_and(|deadline| deadline <= now)
    }
    fn load(&self) -> Result<State> {
        let path = self.path();
        let file = match File::open(&path) {
            Ok(file) => Some(file),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => {
                return Err(error).context(format!("failed to read {}", path.display()));
            }
        };
        let Some(mut file) = file else {
            return Ok(State::default());
        };
        let hard_limit = capacity::recovery_limit(self.limits);
        let max_bytes = u64::try_from(hard_limit).expect("serialized byte limit fits u64");
        let mut text = String::new();
        file.by_ref()
            .take(max_bytes.saturating_add(1))
            .read_to_string(&mut text)
            .context(format!("failed to read {}", path.display()))?;
        if text.len() > hard_limit {
            anyhow::bail!("user decision document exceeds its {hard_limit} byte hard limit");
        }
        let mut state: State =
            serde_json::from_str(&text).context(format!("failed to parse {}", path.display()))?;
        if state
            .decisions
            .iter()
            .any(|decision| decision.validate_resource_policy().is_err())
            || state
                .events
                .iter()
                .any(|event| event.answer.validate_resource_policy().is_err())
            || !state.expired_idempotency.valid()
        {
            anyhow::bail!("user decision document violates the resource policy");
        }
        let mut pending_by_workspace = BTreeMap::new();
        for decision in state
            .decisions
            .iter()
            .filter(|decision| decision.status == UserDecisionStatus::Pending)
        {
            *pending_by_workspace
                .entry(decision.owner.workspace_id)
                .or_insert(0_usize) += 1;
        }
        if pending_by_workspace.values().sum::<usize>() > self.limits.pending_global
            || pending_by_workspace
                .values()
                .any(|pending| *pending > self.limits.pending_per_workspace)
        {
            anyhow::bail!("user decision document exceeds its pending hard limit");
        }
        capacity::recover(&mut state, self.limits, text.len())?;
        Ok(state)
    }
    fn mutate<T>(&self, f: impl FnOnce(&mut State) -> T) -> Result<T> {
        let _lock = StoreLock::acquire(&self.dir)?;
        let mut state = self.load()?;
        let result = f(&mut state);
        if !compact_bounded(&mut state, self.limits)? {
            anyhow::bail!("user decision store capacity is exhausted by protected records");
        }
        json_file::write_atomic(&self.dir, &self.path(), &state)?;
        Ok(result)
    }

    fn mutate_decision<T>(
        &self,
        f: impl FnOnce(&mut State) -> Result<T, UserDecisionError>,
    ) -> Result<Result<T, UserDecisionError>> {
        let _lock = StoreLock::acquire(&self.dir)?;
        let mut state = self.load()?;
        let result = f(&mut state);
        if result.is_err() {
            return Ok(result);
        }
        if !compact_bounded(&mut state, self.limits)? {
            return Ok(Err(UserDecisionError::CapacityReached));
        }
        json_file::write_atomic(&self.dir, &self.path(), &state)?;
        Ok(result)
    }
}

/// Drop the terminal decisions past [`TERMINAL_RETENTION`], oldest first.
///
/// Two classes are never dropped, because dropping them would lose state a
/// caller is still owed:
///
/// - **pending** — someone is blocked waiting for the answer;
/// - **referenced by an un-acknowledged event** — the answer has not reached its
///   caller; reconnect discovery returns the answer from this retained record.
///
/// Recent completed records answer retries until new admission or legacy
/// recovery needs their space. Tombstones continue preventing duplicate human
/// questions after those records have been reclaimed.
///
/// Running on every mutation keeps the bound a property of the document rather
/// than of a maintenance tick that may never run.
fn compact_bounded(state: &mut State, limits: StoreLimits) -> Result<bool> {
    let referenced: Vec<UserDecisionId> =
        state.events.iter().map(|event| event.decision_id).collect();
    let evictable = |decision: &UserDecision| {
        decision.status != UserDecisionStatus::Pending
            && !referenced.contains(&decision.decision_id)
    };
    let mut evictable_count = state.decisions.iter().filter(|d| evictable(d)).count();
    let over = evictable_count.saturating_sub(limits.terminal_retention);
    if over > 0 {
        drop_oldest_evictable(state, &referenced, over);
        evictable_count -= over;
    }

    // Legacy pending records may finish above the ordinary budget. Keeping a
    // minimum history larger than that budget would reject every future request
    // even after all answers were acknowledged. During recovery only, reclaim
    // completed history until ordinary admission can resume. Pending decisions
    // and answers whose receipt has not been acknowledged remain protected.
    while state.recovery_bytes > 0
        && evictable_count > 0
        && capacity::reserved_len(state)? > limits.max_serialized_bytes
    {
        drop_oldest_evictable(state, &referenced, 1);
        evictable_count -= 1;
    }

    while capacity::reserved_len(state)? > limits.max_serialized_bytes + state.recovery_bytes {
        if evictable_count <= limits.minimum_terminal_retention {
            return Ok(false);
        }
        drop_oldest_evictable(state, &referenced, 1);
        evictable_count -= 1;
    }
    state.recovery_bytes = state
        .recovery_bytes
        .min(capacity::reserved_len(state)?.saturating_sub(limits.max_serialized_bytes));
    Ok(true)
}

/// Removes up to `count` oldest completed records and remembers any
/// idempotency keys before the records disappear.
fn drop_oldest_evictable(state: &mut State, referenced: &[UserDecisionId], count: usize) {
    let mut candidates: Vec<_> = state
        .decisions
        .iter()
        .filter(|decision| {
            decision.status != UserDecisionStatus::Pending
                && !referenced.contains(&decision.decision_id)
        })
        .collect();
    // A question can remain pending for days. Retain the most recently completed
    // answers, irrespective of when their questions were appended.
    candidates.sort_by_key(|decision| decision.resolved_at.unwrap_or(decision.created_at));
    let ids: Vec<_> = candidates
        .iter()
        .take(count)
        .map(|decision| decision.decision_id)
        .collect();
    let mut expired_keys = Vec::new();
    state.decisions.retain(|decision| {
        if !ids.contains(&decision.decision_id) {
            return true;
        }
        if let Some(key) = &decision.idempotency_key {
            expired_keys.push((decision.owner.clone(), key.clone()));
        }
        false
    });
    for (owner, key) in expired_keys {
        state.expired_idempotency.insert(&owner, &key);
    }
}

fn serialized_len(state: &State) -> Result<usize> {
    Ok(serde_json::to_string_pretty(state)?.len() + 1)
}
fn same_request(a: &UserDecision, b: &UserDecision) -> bool {
    a.title == b.title
        && a.prompt == b.prompt
        && a.options == b.options
        && a.allow_freeform == b.allow_freeform
        && a.allow_comment == b.allow_comment
        && a.require_confirmation == b.require_confirmation
        && a.recommendation == b.recommendation
        && a.selection_limits == b.selection_limits
        && a.selection_mode == b.selection_mode
        && a.context == b.context
        && a.expires_at == b.expires_at
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{
        id::{AgentId, OperationId, SessionId},
        user_decision::{UserDecisionOption, UserDecisionOwner, UserDecisionPolicy},
    };
    use chrono::TimeZone as _;
    pub(super) fn item() -> UserDecision {
        UserDecision {
            decision_id: UserDecisionId::new(),
            owner: UserDecisionOwner {
                workspace_id: WorkspaceId::new(),
                session_id: Some(SessionId::new()),
                caller: CallerRef {
                    session_id: Some(SessionId::new()),
                    agent_id: AgentId::new(),
                },
                run_id: OperationId::new(),
            },
            title: "t".into(),
            prompt: "p".into(),
            options: vec![UserDecisionOption {
                pros: Vec::new(),
                cons: Vec::new(),
                id: "a".into(),
                label: "A".into(),
                description: None,
            }],
            allow_freeform: false,
            allow_comment: false,
            require_confirmation: false,
            recommendation: None,
            selection_limits: None,
            selection_mode: crate::domain::user_decision::UserDecisionSelectionMode::Single,
            context: Vec::new(),
            expires_at: None,
            idempotency_key: Some("k".into()),
            status: UserDecisionStatus::Pending,
            answer: None,
            created_at: Utc::now(),
            resolved_at: None,
        }
    }
    pub(super) fn fixed_now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 8, 27, 12, 0, 0)
            .single()
            .unwrap()
    }
    pub(super) fn small_limits(
        max_serialized_bytes: usize,
        terminal_retention: usize,
    ) -> StoreLimits {
        StoreLimits {
            max_serialized_bytes,
            terminal_retention,
            minimum_terminal_retention: 0,
            pending_per_workspace: 8,
            pending_global: 16,
        }
    }

    fn later_owner(owner: &UserDecisionOwner) -> UserDecisionOwner {
        UserDecisionOwner {
            run_id: OperationId::new(),
            caller: CallerRef {
                session_id: owner.session_id,
                agent_id: AgentId::new(),
            },
            ..owner.clone()
        }
    }

    #[test]
    fn inherited_owners_replay_legacy_requests_without_rewriting_their_owners() {
        let temp = tempfile::tempdir().unwrap();
        let store = UserDecisionStore::new(temp.path());
        let mut older = item();
        older.idempotency_key = Some("older-only".into());
        let mut newer = older.clone();
        newer.decision_id = UserDecisionId::new();
        newer.owner = later_owner(&older.owner);
        newer.idempotency_key = Some("newer-only".into());
        let owners = [newer.owner.clone(), older.owner.clone()];
        let older = store.create_with_default_expiry(older).unwrap().unwrap();
        let newer = store.create_with_default_expiry(newer).unwrap().unwrap();
        let before = std::fs::read(store.path()).unwrap();
        for original in [&older, &newer] {
            let mut retry = original.clone();
            retry.decision_id = UserDecisionId::new();
            retry.owner = owners[0].clone();
            retry.created_at += chrono::Duration::days(3);
            retry.expires_at = None;
            assert_eq!(
                store
                    .create_with_default_expiry_for_owners(retry, &owners)
                    .unwrap()
                    .unwrap(),
                *original
            );
        }
        assert_eq!(std::fs::read(store.path()).unwrap(), before);

        let mut fresh = newer;
        fresh.decision_id = UserDecisionId::new();
        fresh.idempotency_key = Some("new-key".into());
        fresh.expires_at = None;
        assert_eq!(
            store
                .create_with_default_expiry_for_owners(fresh.clone(), &owners)
                .unwrap()
                .unwrap()
                .owner,
            owners[0]
        );
        fresh.decision_id = UserDecisionId::new();
        fresh.idempotency_key = None;
        let first = store
            .create_with_default_expiry_for_owners(fresh.clone(), &owners)
            .unwrap()
            .unwrap();
        fresh.decision_id = UserDecisionId::new();
        let second = store
            .create_with_default_expiry_for_owners(fresh, &owners)
            .unwrap()
            .unwrap();
        assert_ne!(first.decision_id, second.decision_id);
        assert_eq!(second.owner, owners[0]);
    }

    #[test]
    fn inherited_duplicate_keys_choose_the_latest_owner_without_conflict_fallback() {
        let temp = tempfile::tempdir().unwrap();
        let store = UserDecisionStore::new(temp.path());
        let older = item();
        let mut newer = older.clone();
        newer.decision_id = UserDecisionId::new();
        newer.owner = later_owner(&older.owner);
        newer.title = "the newer question".into();
        let owners = [newer.owner.clone(), older.owner.clone()];
        let older = store.create_with_default_expiry(older).unwrap().unwrap();
        let newer = store.create_with_default_expiry(newer).unwrap().unwrap();
        let resolved = store
            .resolve(
                newer.owner.workspace_id,
                newer.decision_id,
                UserDecisionAnswer::Option {
                    option_id: "a".into(),
                    comment: None,
                },
                Utc::now(),
            )
            .unwrap()
            .unwrap();
        let mut retry = newer;
        retry.expires_at = None;
        assert_eq!(
            store
                .create_with_default_expiry_for_owners(retry.clone(), &owners)
                .unwrap()
                .unwrap(),
            resolved
        );
        let before = std::fs::read(store.path()).unwrap();
        retry.title.clone_from(&older.title);
        assert_eq!(
            store
                .create_with_default_expiry_for_owners(retry.clone(), &owners)
                .unwrap(),
            Err(UserDecisionError::IdempotencyConflict)
        );
        assert_eq!(std::fs::read(store.path()).unwrap(), before);

        // A new conversation has a disjoint authority set even with the same key.
        retry.decision_id = UserDecisionId::new();
        retry.owner = later_owner(&owners[0]);
        let separate = store
            .create_with_default_expiry_for_owners(retry.clone(), &[retry.owner.clone()])
            .unwrap()
            .unwrap();
        assert_ne!(separate.decision_id, older.decision_id);
        assert_ne!(separate.decision_id, resolved.decision_id);
    }

    #[test]
    fn inherited_tombstones_do_not_recreate_questions_or_return_an_older_answer() {
        let temp = tempfile::tempdir().unwrap();
        let store = UserDecisionStore::new(temp.path());
        let decision = store.create_with_default_expiry(item()).unwrap().unwrap();
        let newer = later_owner(&decision.owner);
        let owners = [newer.clone(), decision.owner.clone()];
        let mut state = store.load().unwrap();
        state.expired_idempotency.insert(&newer, "k");
        state.expired_idempotency.insert(&decision.owner, "lost");
        json_file::write_atomic(temp.path(), &store.path(), &state).unwrap();
        let before = std::fs::read(store.path()).unwrap();
        let mut retry = decision;
        retry.owner = newer;
        retry.expires_at = None;
        for key in ["k", "lost"] {
            retry.idempotency_key = Some(key.into());
            assert_eq!(
                store
                    .create_with_default_expiry_for_owners(retry.clone(), &owners)
                    .unwrap(),
                Err(UserDecisionError::IdempotencyExpired)
            );
            assert_eq!(std::fs::read(store.path()).unwrap(), before);
        }
    }

    #[test]
    fn inherited_owner_scope_mismatch_is_rejected_before_any_write() {
        let temp = tempfile::tempdir().unwrap();
        let store = UserDecisionStore::new(temp.path());
        let decision = item();
        let later = later_owner(&decision.owner);
        let mut other_workspace = later.clone();
        other_workspace.workspace_id = WorkspaceId::new();
        let mut other_session = later.clone();
        other_session.session_id = None;
        for owners in [
            vec![],
            vec![later],
            vec![decision.owner.clone(), other_workspace],
            vec![decision.owner.clone(), other_session],
        ] {
            assert_eq!(
                store
                    .create_with_default_expiry_for_owners(decision.clone(), &owners)
                    .unwrap(),
                Err(UserDecisionError::InvalidRequest)
            );
            assert!(!store.path().exists());
        }
    }

    #[test]
    fn forget_workspace_removes_decisions_and_answers_by_exact_owner() {
        let tmp = tempfile::tempdir().unwrap();
        let store = UserDecisionStore::new(tmp.path());
        let target = item();
        let sibling = item();
        let mut pending = item();
        pending.owner.workspace_id = target.owner.workspace_id;
        store.create(pending).unwrap().unwrap();
        for decision in [&target, &sibling] {
            store.create(decision.clone()).unwrap().unwrap();
            store
                .resolve(
                    decision.owner.workspace_id,
                    decision.decision_id,
                    UserDecisionAnswer::Option {
                        option_id: "a".into(),
                        comment: None,
                    },
                    Utc::now(),
                )
                .unwrap()
                .unwrap();
        }
        let original = store.load().unwrap();
        let mut conflict = original.clone();
        conflict.decisions[2].decision_id = target.decision_id;
        json_file::write_atomic(tmp.path(), &store.path(), &conflict).unwrap();
        let before = std::fs::read(store.path()).unwrap();
        assert!(store.forget_workspace(target.owner.workspace_id).is_err());
        assert_eq!(std::fs::read(store.path()).unwrap(), before);

        json_file::write_atomic(tmp.path(), &store.path(), &original).unwrap();
        for _ in 0..2 {
            store.forget_workspace(target.owner.workspace_id).unwrap();
            let retained = store.load().unwrap();
            assert_eq!(retained.decisions, original.decisions[2..]);
            assert_eq!(retained.events, original.events[1..]);
        }
    }

    #[test]
    fn human_inventory_includes_pending_decisions_from_each_workspace() {
        let temp = tempfile::tempdir().unwrap();
        let store = UserDecisionStore::new(temp.path());
        let first = item();
        let second = item();
        let terminal = item();
        assert_eq!(store.pending_all().unwrap(), [] as [UserDecision; 0]);
        for decision in [&first, &second, &terminal] {
            store.create(decision.clone()).unwrap().unwrap();
        }
        store
            .terminal(
                terminal.owner.workspace_id,
                terminal.decision_id,
                UserDecisionStatus::Cancelled,
                Utc::now(),
            )
            .unwrap()
            .unwrap();
        assert_eq!(
            store.pending_all().unwrap(),
            vec![first.clone(), second.clone()]
        );
        assert_eq!(
            store.pending(first.owner.workspace_id).unwrap(),
            vec![first]
        );
        assert_eq!(
            store.pending(second.owner.workspace_id).unwrap(),
            vec![second]
        );
    }

    #[test]
    fn scoped_inventory_pages_filter_before_revision_and_offset_calculation() {
        use crate::infrastructure::ipc::UserDecisionPage;

        let temp = tempfile::tempdir().unwrap();
        let store = UserDecisionStore::new(temp.path());
        let mut first = item();
        first.idempotency_key = None;
        let workspace = first.owner.workspace_id;
        let mut inherited = first.clone();
        inherited.decision_id = UserDecisionId::new();
        inherited.owner = later_owner(&first.owner);
        inherited.prompt = "p".repeat(4096);
        let mut sibling = first.clone();
        sibling.decision_id = UserDecisionId::new();
        sibling.owner.caller.agent_id = AgentId::new();
        let mut fresh_run = first.clone();
        fresh_run.decision_id = UserDecisionId::new();
        fresh_run.owner.run_id = OperationId::new();
        let foreign = item();
        // Interleave unauthorized records so global offsets cannot work.
        for decision in [&foreign, &first, &sibling, &inherited, &fresh_run] {
            store.create(decision.clone()).unwrap().unwrap();
        }
        let owners = [first.owner.clone(), inherited.owner.clone()];
        let scope = UserDecisionScope::Owners(&owners);
        let first_page = store.pending_page(scope, None, 2048).unwrap().unwrap();
        assert_eq!(first_page.decisions, vec![first.clone()]);
        let cursor = first_page.next_cursor.unwrap();
        assert_eq!(cursor.offset, 1);
        assert_eq!(
            store
                .pending_page(UserDecisionScope::Owners(&[]), None, 2048)
                .unwrap()
                .unwrap(),
            UserDecisionPage {
                deferred: Vec::new(),
                decisions: vec![],
                next_cursor: None
            }
        );
        assert_eq!(
            store
                .pending_page(UserDecisionScope::Workspace(workspace), None, 16_384)
                .unwrap()
                .unwrap()
                .decisions,
            vec![first.clone(), sibling.clone(), inherited.clone(), fresh_run]
        );
        for other_scope in [
            UserDecisionScope::All,
            UserDecisionScope::Workspace(workspace),
            UserDecisionScope::Owners(&owners[..1]),
        ] {
            assert_eq!(
                store
                    .pending_page(other_scope, Some(&cursor), 16_384)
                    .unwrap(),
                Err(UserDecisionPageError::RevisionConflict)
            );
        }
        // Mutations outside the authenticated scope do not invalidate it.
        for decision in [&foreign, &sibling] {
            store
                .resolve(
                    decision.owner.workspace_id,
                    decision.decision_id,
                    UserDecisionAnswer::Option {
                        option_id: "a".into(),
                        comment: None,
                    },
                    Utc::now(),
                )
                .unwrap()
                .unwrap();
        }
        let before = std::fs::read(store.path()).unwrap();
        assert_eq!(
            store
                .pending_page(scope, Some(&cursor), 16_384)
                .unwrap()
                .unwrap(),
            UserDecisionPage {
                deferred: Vec::new(),
                decisions: vec![inherited],
                next_cursor: None
            }
        );
        assert_eq!(std::fs::read(store.path()).unwrap(), before);
        assert_eq!(store.events().unwrap().len(), 2);
        store
            .terminal(
                workspace,
                first.decision_id,
                UserDecisionStatus::Cancelled,
                Utc::now(),
            )
            .unwrap()
            .unwrap();
        assert_eq!(
            store.pending_page(scope, Some(&cursor), 16_384).unwrap(),
            Err(UserDecisionPageError::RevisionConflict)
        );
    }

    #[test]
    fn human_inventory_pages_preserve_large_cross_workspace_backlogs() {
        use crate::infrastructure::ipc::{DEFAULT_MAX_FRAME_BYTES, UserDecisionPage};

        let temp = tempfile::tempdir().unwrap();
        let store = UserDecisionStore::new(temp.path());
        let workspaces = [WorkspaceId::new(), WorkspaceId::new()];
        let mut expected = Vec::new();
        for workspace in workspaces {
            for _ in 0..40 {
                let mut decision = item();
                decision.owner.workspace_id = workspace;
                decision.prompt = "p".repeat(UserDecisionPolicy::PROMPT_MAX_BYTES);
                decision.idempotency_key = None;
                expected.push(store.create(decision).unwrap().unwrap());
            }
            assert!(
                serde_json::to_vec(&store.pending(workspace).unwrap())
                    .unwrap()
                    .len()
                    < DEFAULT_MAX_FRAME_BYTES
            );
        }
        assert!(serde_json::to_vec(&expected).unwrap().len() > DEFAULT_MAX_FRAME_BYTES);
        // A smaller negotiated frame exercises multiple continuations and
        // their stable revision. The daemon tests measure exact envelope sizes.
        let budget = DEFAULT_MAX_FRAME_BYTES / 2;
        let mut collected = Vec::new();
        let mut cursor = None;
        let mut pages = 0;
        loop {
            let page = store
                .pending_page(UserDecisionScope::All, cursor.as_ref(), budget)
                .unwrap()
                .unwrap();
            let encoded = serde_json::to_vec(&page).unwrap();
            assert!(encoded.len() <= budget);
            assert_eq!(
                serde_json::from_slice::<UserDecisionPage>(&encoded).unwrap(),
                page
            );
            assert_ne!(page.decisions, [] as [UserDecision; 0]);
            collected.extend(page.decisions);
            pages += 1;
            let Some(next) = page.next_cursor else {
                break;
            };
            assert_eq!(next.offset, collected.len());
            if let Some(previous) = &cursor {
                assert_eq!(next.revision, previous.revision);
            }
            cursor = Some(next);
        }
        assert!(pages >= 3);
        assert_eq!(collected, expected);
    }

    #[test]
    fn human_inventory_pages_keep_empty_observations_bounded() {
        use crate::infrastructure::ipc::UserDecisionPage;

        let temp = tempfile::tempdir().unwrap();
        let store = UserDecisionStore::new(temp.path());
        let empty = UserDecisionPage {
            deferred: Vec::new(),
            decisions: vec![],
            next_cursor: None,
        };
        let empty_bytes = serde_json::to_vec(&empty).unwrap().len();
        assert_eq!(
            store
                .pending_page(UserDecisionScope::All, None, empty_bytes)
                .unwrap(),
            Ok(empty)
        );
        assert_eq!(
            store
                .pending_page(UserDecisionScope::All, None, empty_bytes - 1)
                .unwrap(),
            Err(UserDecisionPageError::PageTooSmall)
        );
    }

    #[test]
    #[allow(clippy::too_many_lines)] // One snapshot fixes full-record, deferred-reference and cursor boundaries together.
    fn human_inventory_pages_enforce_exact_byte_and_cursor_boundaries() {
        use crate::infrastructure::ipc::{UserDecisionCursor, UserDecisionPage};

        let temp = tempfile::tempdir().unwrap();
        let store = UserDecisionStore::new(temp.path());
        let first = item();
        let mut second = item();
        // JSON escaping must count toward the transport budget.
        second.prompt = "\"\\\n".repeat(1024);
        store.create(first.clone()).unwrap().unwrap();
        store.create(second.clone()).unwrap().unwrap();
        let cursor = store
            .pending_page(UserDecisionScope::All, None, 2048)
            .unwrap()
            .unwrap()
            .next_cursor
            .unwrap();
        let first_page = UserDecisionPage {
            deferred: Vec::new(),
            decisions: vec![first.clone()],
            next_cursor: Some(cursor.clone()),
        };
        let first_bytes = serde_json::to_vec(&first_page).unwrap().len();
        assert_eq!(
            store
                .pending_page(UserDecisionScope::All, None, first_bytes)
                .unwrap(),
            Ok(first_page)
        );
        let deferred_first = UserDecisionPage {
            deferred: vec![wire::reference(&first)],
            decisions: Vec::new(),
            next_cursor: Some(cursor.clone()),
        };
        let deferred_first_bytes = serde_json::to_vec(&deferred_first).unwrap().len();
        assert_eq!(
            store
                .pending_page(UserDecisionScope::All, None, first_bytes - 1)
                .unwrap(),
            Ok(deferred_first)
        );
        assert_eq!(
            store
                .pending_page(UserDecisionScope::All, None, deferred_first_bytes - 1)
                .unwrap(),
            Err(UserDecisionPageError::PageTooSmall)
        );
        let deferred_last = UserDecisionPage {
            deferred: vec![wire::reference(&second)],
            decisions: Vec::new(),
            next_cursor: None,
        };
        let last_page = UserDecisionPage {
            deferred: Vec::new(),
            decisions: vec![second],
            next_cursor: None,
        };
        let last_bytes = serde_json::to_vec(&last_page).unwrap().len();
        assert_eq!(
            store
                .pending_page(UserDecisionScope::All, Some(&cursor), last_bytes)
                .unwrap(),
            Ok(last_page)
        );
        assert_eq!(
            store
                .pending_page(UserDecisionScope::All, Some(&cursor), last_bytes - 1)
                .unwrap(),
            Ok(deferred_last)
        );
        for offset in [0, 2, usize::MAX] {
            assert_eq!(
                store
                    .pending_page(
                        UserDecisionScope::All,
                        Some(&UserDecisionCursor {
                            offset,
                            ..cursor.clone()
                        }),
                        last_bytes
                    )
                    .unwrap(),
                Err(UserDecisionPageError::InvalidCursor)
            );
        }
        assert_eq!(
            store
                .pending_page(
                    UserDecisionScope::All,
                    Some(&UserDecisionCursor {
                        revision: "old".into(),
                        ..cursor.clone()
                    }),
                    last_bytes
                )
                .unwrap(),
            Err(UserDecisionPageError::RevisionConflict)
        );
        store
            .terminal(
                first.owner.workspace_id,
                first.decision_id,
                UserDecisionStatus::Cancelled,
                Utc::now(),
            )
            .unwrap()
            .unwrap();
        assert_eq!(
            store
                .pending_page(UserDecisionScope::All, Some(&cursor), last_bytes)
                .unwrap(),
            Err(UserDecisionPageError::RevisionConflict)
        );
        std::fs::write(store.path(), "{").unwrap();
        assert!(
            store
                .pending_page(UserDecisionScope::All, None, last_bytes)
                .is_err()
        );
    }

    #[test]
    fn retry_and_resolve_are_durable_and_once() {
        let temp = tempfile::tempdir().unwrap();
        let store = UserDecisionStore::new(temp.path());
        let decision = item();
        let workspace = decision.owner.workspace_id;
        assert_eq!(
            store.create(decision.clone()).unwrap().unwrap().decision_id,
            decision.decision_id
        );
        assert_eq!(
            store.create(decision.clone()).unwrap().unwrap().decision_id,
            decision.decision_id
        );
        let resolved = store
            .resolve(
                workspace,
                decision.decision_id,
                UserDecisionAnswer::Option {
                    comment: None,
                    option_id: "a".into(),
                },
                Utc::now(),
            )
            .unwrap()
            .unwrap();
        assert_eq!(resolved.status, UserDecisionStatus::Resolved);
        let event = store.events().unwrap().pop().unwrap();
        assert_eq!(event.decision_id, decision.decision_id);
        assert_eq!(event.recipient, decision.owner.caller);
        assert_eq!(
            store.get(workspace, event.decision_id).unwrap(),
            Some(resolved.clone())
        );
        assert_eq!(Some(event.answer.clone()), resolved.answer);
        assert!(store.ack_event(event.decision_id).unwrap());
        assert!(!store.ack_event(event.decision_id).unwrap());
        assert_eq!(
            store.events().unwrap(),
            [] as [UserDecisionResolvedEvent; 0]
        );
        assert_eq!(
            store
                .resolve(
                    workspace,
                    decision.decision_id,
                    UserDecisionAnswer::Option {
                        comment: None,
                        option_id: "a".into()
                    },
                    Utc::now()
                )
                .unwrap(),
            Err(UserDecisionError::Terminal)
        );
        assert_eq!(
            UserDecisionStore::new(temp.path())
                .get(workspace, decision.decision_id)
                .unwrap()
                .unwrap()
                .answer,
            resolved.answer
        );
    }

    #[test]
    fn resolved_event_is_acknowledged_once_across_reopen() {
        let temp = tempfile::tempdir().unwrap();
        let store = UserDecisionStore::new(temp.path());
        let decision = item();
        store.create(decision.clone()).unwrap().unwrap();
        store
            .resolve(
                decision.owner.workspace_id,
                decision.decision_id,
                UserDecisionAnswer::Option {
                    comment: None,
                    option_id: "a".into(),
                },
                Utc::now(),
            )
            .unwrap()
            .unwrap();

        let reopened = UserDecisionStore::new(temp.path());
        assert!(reopened.ack_event(decision.decision_id).unwrap());
        assert!(!reopened.ack_event(decision.decision_id).unwrap());
        assert_eq!(
            UserDecisionStore::new(temp.path()).events().unwrap(),
            [] as [UserDecisionResolvedEvent; 0]
        );
    }

    #[test]
    fn an_expiry_sweep_with_nothing_due_performs_no_write() {
        use std::os::unix::fs::MetadataExt;

        let temp = tempfile::tempdir().unwrap();
        let store = UserDecisionStore::new(temp.path());
        // With no decisions at all the sweep must not even create the document,
        // so an idle daemon's maintenance tick costs one read and no fsync.
        assert_eq!(
            store.expire_due(Utc::now()).unwrap(),
            [] as [UserDecisionId; 0]
        );
        assert!(!store.path().exists());

        // A decision that is not yet due must not be rewritten either. An atomic
        // replacement always lands on a new inode, so the inode is what proves no
        // write happened rather than merely no visible change.
        let mut decision = item();
        decision.expires_at = Some(Utc::now() + chrono::Duration::seconds(60));
        store.create(decision).unwrap().unwrap();
        let before = std::fs::metadata(store.path()).unwrap().ino();
        assert_eq!(
            store.expire_due(Utc::now()).unwrap(),
            [] as [UserDecisionId; 0]
        );
        assert_eq!(std::fs::metadata(store.path()).unwrap().ino(), before);
    }

    #[test]
    fn due_pending_decisions_expire_without_creating_a_delivery() {
        let temp = tempfile::tempdir().unwrap();
        let store = UserDecisionStore::new(temp.path());
        let mut decision = item();
        let now = Utc::now();
        decision.created_at = now - chrono::Duration::seconds(1);
        decision.expires_at = Some(now);
        store.create(decision.clone()).unwrap().unwrap();

        assert_eq!(store.expire_due(now).unwrap(), vec![decision.decision_id]);
        assert_eq!(store.expire_due(now).unwrap(), [] as [UserDecisionId; 0]);
        assert_eq!(
            store
                .get(decision.owner.workspace_id, decision.decision_id)
                .unwrap()
                .unwrap()
                .status,
            UserDecisionStatus::Expired
        );
        assert_eq!(
            store.events().unwrap(),
            [] as [UserDecisionResolvedEvent; 0]
        );
    }

    #[test]
    fn inbox_ignores_an_event_without_its_resolved_record() {
        let temp = tempfile::tempdir().unwrap();
        let store = UserDecisionStore::new(temp.path());
        let decision = item();
        let state = serde_json::json!({
            "decisions": [],
            "events": [{
                "decision_id": decision.decision_id,
                "recipient": decision.owner.caller,
                "answer": {"kind":"option", "option_id":"a"},
                "created_at": Utc::now(),
            }],
        });
        std::fs::write(store.path(), serde_json::to_vec(&state).unwrap()).unwrap();
        let before = std::fs::read(store.path()).unwrap();
        let page = store
            .inbox_page(
                UserDecisionScope::Workspace(decision.owner.workspace_id),
                None,
                crate::infrastructure::ipc::DEFAULT_MAX_FRAME_BYTES,
            )
            .unwrap()
            .unwrap();
        assert_eq!(page.decisions, [] as [UserDecision; 0]);
        assert_eq!(page.deferred, [] as [wire::DecisionReference; 0]);
        assert_eq!(std::fs::read(store.path()).unwrap(), before);
        assert_eq!(store.events().unwrap().len(), 1);
    }
    #[test]
    fn foreign_or_terminal_changes_do_not_deliver() {
        let temp = tempfile::tempdir().unwrap();
        let store = UserDecisionStore::new(temp.path());
        let decision = item();
        store.create(decision.clone()).unwrap().unwrap();
        assert_eq!(
            store
                .resolve(
                    WorkspaceId::new(),
                    decision.decision_id,
                    UserDecisionAnswer::Option {
                        comment: None,
                        option_id: "a".into()
                    },
                    Utc::now()
                )
                .unwrap(),
            Err(UserDecisionError::Terminal)
        );
        store
            .terminal(
                decision.owner.workspace_id,
                decision.decision_id,
                UserDecisionStatus::Cancelled,
                Utc::now(),
            )
            .unwrap()
            .unwrap();
        assert_eq!(
            store.events().unwrap(),
            [] as [UserDecisionResolvedEvent; 0]
        );
    }

    #[test]
    fn store_lists_pending_and_rejects_conflicting_key_and_terminal_mutation() {
        let temp = tempfile::tempdir().unwrap();
        let store = UserDecisionStore::new(temp.path());
        let decision = item();
        let workspace = decision.owner.workspace_id;
        assert!(
            store
                .get(workspace, decision.decision_id)
                .unwrap()
                .is_none()
        );
        store.create(decision.clone()).unwrap().unwrap();
        assert_eq!(store.pending(workspace).unwrap(), vec![decision.clone()]);
        assert_eq!(
            store.pending(WorkspaceId::new()).unwrap(),
            [] as [UserDecision; 0]
        );

        let mut conflict = decision.clone();
        conflict.title = "other".into();
        assert_eq!(
            store.create(conflict).unwrap(),
            Err(UserDecisionError::IdempotencyConflict)
        );
        let expired = store
            .terminal(
                workspace,
                decision.decision_id,
                UserDecisionStatus::Expired,
                Utc::now(),
            )
            .unwrap()
            .unwrap();
        assert_eq!(expired.status, UserDecisionStatus::Expired);
        assert_eq!(store.pending(workspace).unwrap(), [] as [UserDecision; 0]);
        assert_eq!(
            store
                .terminal(
                    workspace,
                    decision.decision_id,
                    UserDecisionStatus::Cancelled,
                    Utc::now(),
                )
                .unwrap(),
            Err(UserDecisionError::Terminal)
        );
        assert_eq!(
            store
                .terminal(
                    WorkspaceId::new(),
                    decision.decision_id,
                    UserDecisionStatus::Cancelled,
                    Utc::now(),
                )
                .unwrap(),
            Err(UserDecisionError::Terminal)
        );
    }

    #[test]
    fn default_deadline_retries_keep_original_identity_and_terminal_state() {
        let temp = tempfile::tempdir().unwrap();
        let store = UserDecisionStore::new(temp.path());
        let request = item();
        let first = store
            .create_with_default_expiry(request.clone())
            .unwrap()
            .unwrap();
        assert_eq!(
            first.expires_at,
            Some(request.created_at + chrono::Duration::hours(24))
        );
        let mut retry = request.clone();
        retry.decision_id = UserDecisionId::new();
        retry.created_at += chrono::Duration::hours(48);
        // Reopen to exercise durable replay, not an in-memory cache.
        let store = UserDecisionStore::new(temp.path());
        assert_eq!(
            store
                .create_with_default_expiry(retry.clone())
                .unwrap()
                .unwrap(),
            first
        );
        let terminal = store
            .terminal(
                first.owner.workspace_id,
                first.decision_id,
                UserDecisionStatus::Expired,
                retry.created_at,
            )
            .unwrap()
            .unwrap();
        assert_eq!(
            store
                .create_with_default_expiry(retry.clone())
                .unwrap()
                .unwrap(),
            terminal
        );
        retry.prompt.push_str("changed");
        assert_eq!(
            store.create_with_default_expiry(retry.clone()).unwrap(),
            Err(UserDecisionError::IdempotencyConflict)
        );
        retry.prompt = request.prompt;
        retry.expires_at = Some(retry.created_at + chrono::Duration::hours(1));
        assert_eq!(
            store.create_with_default_expiry(retry).unwrap(),
            Err(UserDecisionError::IdempotencyConflict)
        );
        assert_eq!(store.pending(first.owner.workspace_id).unwrap().len(), 0);
    }

    #[test]
    fn explicit_deadline_replays_after_expiry_without_readmitting_or_changing_content() {
        for resolved in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let store = UserDecisionStore::new(temp.path());
            let mut request = item();
            request.expires_at = Some(request.created_at + chrono::Duration::hours(1));
            let first = store
                .create_with_default_expiry(request.clone())
                .unwrap()
                .unwrap();
            let expected = if resolved {
                store
                    .resolve(
                        first.owner.workspace_id,
                        first.decision_id,
                        UserDecisionAnswer::Option {
                            option_id: "a".into(),
                            comment: None,
                        },
                        first.created_at,
                    )
                    .unwrap()
                    .unwrap()
            } else {
                store
                    .terminal(
                        first.owner.workspace_id,
                        first.decision_id,
                        UserDecisionStatus::Expired,
                        first.created_at + chrono::Duration::hours(2),
                    )
                    .unwrap()
                    .unwrap()
            };
            request.created_at += chrono::Duration::hours(2);
            request.decision_id = UserDecisionId::new();
            let store = UserDecisionStore::new(temp.path());
            assert_eq!(
                store.create_with_default_expiry(request.clone()).unwrap(),
                Ok(expected)
            );
            let before = std::fs::read(store.path()).unwrap();
            let mut changed = request.clone();
            changed.prompt.push_str("changed");
            assert_eq!(
                store.create_with_default_expiry(changed).unwrap(),
                Err(UserDecisionError::IdempotencyConflict)
            );
            request.idempotency_key = Some("new request".into());
            assert_eq!(
                store.create_with_default_expiry(request).unwrap(),
                Err(UserDecisionError::InvalidRequest)
            );
            assert_eq!(std::fs::read(store.path()).unwrap(), before);
        }
    }

    #[test]
    fn distinct_requests_without_an_idempotency_key_are_created() {
        let temp = tempfile::tempdir().unwrap();
        let store = UserDecisionStore::new(temp.path());
        let mut first = item();
        first.idempotency_key = None;
        let mut second = first.clone();
        second.decision_id = UserDecisionId::new();
        let workspace = second.owner.workspace_id;
        assert_eq!(store.create(first).unwrap().unwrap().title, "t");
        assert_eq!(store.create(second).unwrap().unwrap().title, "t");
        assert_eq!(store.pending(workspace).unwrap().len(), 2);
    }

    #[test]
    fn invalid_request_is_refused_before_the_store_changes() {
        let temp = tempfile::tempdir().unwrap();
        let store = UserDecisionStore::new(temp.path());
        let mut decision = item();
        decision.options.clear();

        assert_eq!(
            store.create(decision).unwrap(),
            Err(UserDecisionError::InvalidRequest)
        );
        assert!(!store.path().exists());
    }

    #[test]
    fn oversized_answer_is_effect_free_and_oversized_state_fails_closed() {
        let temp = tempfile::tempdir().unwrap();
        let store = UserDecisionStore::new(temp.path());
        let mut decision = item();
        decision.allow_freeform = true;
        decision.idempotency_key = None;
        let workspace = decision.owner.workspace_id;
        let id = decision.decision_id;
        store.create(decision).unwrap().unwrap();
        let before = std::fs::read(store.path()).unwrap();

        assert_eq!(
            store
                .resolve(
                    workspace,
                    id,
                    UserDecisionAnswer::Freeform {
                        text: "a".repeat(UserDecisionPolicy::FREEFORM_ANSWER_MAX_BYTES + 1),
                    },
                    Utc::now(),
                )
                .unwrap(),
            Err(UserDecisionError::InvalidRequest)
        );
        assert_eq!(std::fs::read(store.path()).unwrap(), before);
        assert_eq!(
            store.events().unwrap(),
            [] as [UserDecisionResolvedEvent; 0]
        );

        let mut state = store.load().unwrap();
        state.decisions[0].title = "t".repeat(UserDecisionPolicy::TITLE_MAX_BYTES + 1);
        std::fs::write(store.path(), serde_json::to_vec(&state).unwrap()).unwrap();
        assert!(store.get(workspace, id).is_err());
    }

    #[test]
    fn idempotency_comparison_checks_every_request_field() {
        let temp = tempfile::tempdir().unwrap();
        let store = UserDecisionStore::new(temp.path());
        let decision = item();
        store.create(decision.clone()).unwrap().unwrap();
        let mut variants = Vec::new();
        let mut prompt = decision.clone();
        prompt.prompt = "changed".into();
        variants.push(prompt);
        let mut options = decision.clone();
        options.options[0].label = "changed".into();
        variants.push(options);
        let mut freeform = decision.clone();
        freeform.allow_freeform = true;
        variants.push(freeform);
        let mut expiry = decision;
        expiry.expires_at = Some(Utc::now());
        variants.push(expiry);
        for changed in variants {
            assert_eq!(
                store.create(changed).unwrap(),
                Err(UserDecisionError::IdempotencyConflict)
            );
        }
    }

    /// A decision for the same workspace as `item()` but with its own identity,
    /// so a test can fill the store without tripping idempotency.
    fn distinct(workspace: WorkspaceId) -> UserDecision {
        let mut decision = item();
        decision.owner.workspace_id = workspace;
        decision.decision_id = UserDecisionId::new();
        decision.idempotency_key = None;
        decision
    }

    /// Every mutation rewrites the whole document, so an unbounded history makes
    /// each decision cost more than the last for as long as the daemon lives.
    #[test]
    fn terminal_decisions_are_bounded_while_pending_ones_are_never_dropped() {
        let temp = tempfile::tempdir().unwrap();
        let store = UserDecisionStore::new(temp.path());
        let workspace = WorkspaceId::new();
        let now = Utc::now();

        let mut still_pending = Vec::new();
        for index in 0..3 {
            let decision = distinct(workspace);
            store.create(decision.clone()).unwrap().unwrap();
            let _ = index;
            still_pending.push(decision.decision_id);
        }

        // Well past the retention bound, all of it terminal.
        for _ in 0..(TERMINAL_RETENTION + 50) {
            let decision = distinct(workspace);
            let id = decision.decision_id;
            store.create(decision).unwrap().unwrap();
            store
                .terminal(workspace, id, UserDecisionStatus::Cancelled, now)
                .unwrap()
                .unwrap();
        }

        let kept = store.load().unwrap().decisions;
        let terminal = kept
            .iter()
            .filter(|d| d.status != UserDecisionStatus::Pending)
            .count();
        assert!(
            terminal <= TERMINAL_RETENTION,
            "history grew past its bound: {terminal}"
        );
        // A caller blocked on an answer is never evicted to make room.
        for id in still_pending {
            assert!(
                kept.iter().any(|d| d.decision_id == id),
                "a pending decision was dropped"
            );
        }
    }

    /// An answer that has not reached its caller yet is not history: dropping it
    /// would leave reconnect discovery without the answer it must return.
    #[test]
    fn a_decision_with_an_unacknowledged_delivery_survives_retention() {
        let temp = tempfile::tempdir().unwrap();
        let store = UserDecisionStore::new(temp.path());
        let workspace = WorkspaceId::new();
        let now = Utc::now();

        let awaited = distinct(workspace);
        let awaited_id = awaited.decision_id;
        store.create(awaited).unwrap().unwrap();
        store
            .resolve(
                workspace,
                awaited_id,
                UserDecisionAnswer::Option {
                    comment: None,
                    option_id: "a".into(),
                },
                now,
            )
            .unwrap()
            .unwrap();

        for _ in 0..(TERMINAL_RETENTION + 10) {
            let decision = distinct(workspace);
            let id = decision.decision_id;
            store.create(decision).unwrap().unwrap();
            store
                .terminal(workspace, id, UserDecisionStatus::Cancelled, now)
                .unwrap()
                .unwrap();
        }

        let event = store
            .events()
            .unwrap()
            .into_iter()
            .find(|event| event.decision_id == awaited_id)
            .expect("the delivery is still outstanding");
        let retained = store
            .get(workspace, event.decision_id)
            .unwrap()
            .expect("retention must preserve an unacknowledged answer");
        assert_eq!(retained.status, UserDecisionStatus::Resolved);
        assert_eq!(retained.owner.caller, event.recipient);
        assert_eq!(retained.answer, Some(event.answer));
    }

    /// Pending records cannot be evicted, so saturation has to refuse the new
    /// request. The refusal must leave the store exactly as it was.
    #[test]
    fn a_saturated_workspace_refuses_new_decisions_without_any_effect() {
        let temp = tempfile::tempdir().unwrap();
        let store = UserDecisionStore::new(temp.path());
        let workspace = WorkspaceId::new();
        for _ in 0..PENDING_LIMIT {
            store.create(distinct(workspace)).unwrap().unwrap();
        }

        let before = std::fs::read(store.path()).unwrap();
        assert_eq!(
            store.create(distinct(workspace)).unwrap(),
            Err(UserDecisionError::PendingLimitReached)
        );
        assert_eq!(
            std::fs::read(store.path()).unwrap(),
            before,
            "a refused decision changed the durable document"
        );

        // Another workspace is unaffected: the bound is per workspace so one
        // busy workspace cannot stop the others from asking anything.
        let other = WorkspaceId::new();
        assert!(store.create(distinct(other)).unwrap().is_ok());
    }

    #[test]
    fn pending_decisions_are_also_bounded_across_all_workspaces() {
        let temp = tempfile::tempdir().unwrap();
        let store = UserDecisionStore::new(temp.path());
        for workspace in [WorkspaceId::new(), WorkspaceId::new()] {
            for _ in 0..PENDING_LIMIT {
                store.create(distinct(workspace)).unwrap().unwrap();
            }
        }

        let before = std::fs::read(store.path()).unwrap();
        assert_eq!(
            store.create(distinct(WorkspaceId::new())).unwrap(),
            Err(UserDecisionError::PendingLimitReached)
        );
        assert_eq!(std::fs::read(store.path()).unwrap(), before);
    }

    #[test]
    fn admission_requires_terminal_headroom_and_retains_zero_effect_rejections() {
        let temp = tempfile::tempdir().unwrap();
        let decision = item();
        let state = State {
            decisions: vec![decision.clone()],
            ..State::default()
        };
        let exact = serialized_len(&state).unwrap();
        let store = UserDecisionStore::with_limits(temp.path(), small_limits(exact, 8));
        assert_eq!(
            store.create(decision.clone()).unwrap(),
            Err(UserDecisionError::CapacityReached)
        );
        assert!(!store.path().exists());
        let budget = capacity::reserved_len(&state).unwrap();
        let store = UserDecisionStore::with_limits(temp.path(), small_limits(budget, 8));
        store.create(decision.clone()).unwrap().unwrap();
        let before = std::fs::read(store.path()).unwrap();
        assert_eq!(before.len(), exact);
        let mut second = decision.clone();
        second.decision_id = UserDecisionId::new();
        second.idempotency_key = None;
        assert_eq!(
            store.create(second).unwrap(),
            Err(UserDecisionError::CapacityReached)
        );
        assert_eq!(std::fs::read(store.path()).unwrap(), before);
        store
            .resolve(
                decision.owner.workspace_id,
                decision.decision_id,
                UserDecisionAnswer::Option {
                    comment: None,
                    option_id: "a".into(),
                },
                fixed_now(),
            )
            .unwrap()
            .unwrap();
        assert!(std::fs::metadata(store.path()).unwrap().len() <= budget as u64);
        let oversized = tempfile::tempdir().unwrap();
        let limits = small_limits(64, 8);
        let tiny = UserDecisionStore::with_limits(oversized.path(), limits);
        std::fs::write(
            tiny.path(),
            vec![b' '; capacity::recovery_limit(limits) + 1],
        )
        .unwrap();
        assert!(
            tiny.events()
                .unwrap_err()
                .to_string()
                .contains("hard limit")
        );
    }

    #[test]
    fn legacy_expiry_can_finish_at_the_old_serialized_limit() {
        let temp = tempfile::tempdir().unwrap();
        let mut decision = item();
        decision.created_at = fixed_now();
        decision.expires_at = Some(fixed_now() + chrono::Duration::seconds(1));
        let state = State {
            decisions: vec![decision.clone()],
            ..State::default()
        };
        let exact = serialized_len(&state).unwrap();
        let limits = StoreLimits {
            minimum_terminal_retention: 1,
            ..small_limits(exact, 8)
        };
        let store = UserDecisionStore::with_limits(temp.path(), limits);
        json_file::write_atomic(temp.path(), &store.path(), &state).unwrap();
        assert_eq!(
            store
                .expire_due(fixed_now() + chrono::Duration::seconds(1))
                .unwrap(),
            vec![decision.decision_id]
        );
        assert!(
            store
                .get(decision.owner.workspace_id, decision.decision_id)
                .unwrap()
                .is_none()
        );
        assert_eq!(
            store.create(decision).unwrap(),
            Err(UserDecisionError::IdempotencyExpired)
        );
    }

    #[test]
    fn byte_eviction_tombstones_old_keys_across_restart_and_keeps_recent_retries() {
        let temp = tempfile::tempdir().unwrap();
        let mut first = item();
        first.created_at = fixed_now();
        first.prompt = "p".repeat(UserDecisionPolicy::PROMPT_MAX_BYTES);
        first.idempotency_key = Some("first-key".into());
        let mut second = first.clone();
        second.decision_id = UserDecisionId::new();
        second.idempotency_key = Some("second-key".into());

        let mut tombstones = KeyTombstones::default();
        tombstones.insert(&first.owner, "first-key");
        let compacted = State {
            decisions: vec![second.clone()],
            events: Vec::new(),
            expired_idempotency: tombstones,
            recovery_bytes: 0,
        };
        let budget = capacity::reserved_len(&compacted).unwrap();
        let limits = small_limits(budget, 8);
        let store = UserDecisionStore::with_limits(temp.path(), limits);
        store.create(first.clone()).unwrap().unwrap();
        store
            .terminal(
                first.owner.workspace_id,
                first.decision_id,
                UserDecisionStatus::Cancelled,
                fixed_now(),
            )
            .unwrap()
            .unwrap();

        let mut recent_retry = first.clone();
        recent_retry.decision_id = UserDecisionId::new();
        assert_eq!(
            store.create(recent_retry).unwrap().unwrap().decision_id,
            first.decision_id
        );
        store.create(second.clone()).unwrap().unwrap();
        assert!(std::fs::metadata(store.path()).unwrap().len() <= budget as u64);

        let reopened = UserDecisionStore::with_limits(temp.path(), limits);
        let before = std::fs::read(reopened.path()).unwrap();
        let mut expired_retry = first;
        expired_retry.decision_id = UserDecisionId::new();
        assert_eq!(
            reopened.create(expired_retry).unwrap(),
            Err(UserDecisionError::IdempotencyExpired)
        );
        assert_eq!(std::fs::read(reopened.path()).unwrap(), before);

        let expected = second.decision_id;
        second.decision_id = UserDecisionId::new();
        assert_eq!(
            reopened.create(second).unwrap().unwrap().decision_id,
            expected
        );
    }

    #[test]
    fn byte_pressure_preserves_the_minimum_recent_retry_window() {
        let mut oldest = item();
        oldest.idempotency_key = None;
        oldest.status = UserDecisionStatus::Cancelled;
        oldest.resolved_at = Some(fixed_now());
        let mut newest = oldest.clone();
        newest.decision_id = UserDecisionId::new();
        newest.created_at += chrono::Duration::seconds(1);
        newest.resolved_at = Some(newest.created_at);
        let one_record_budget = serialized_len(&State {
            decisions: vec![newest.clone()],
            ..State::default()
        })
        .unwrap();
        let limits = StoreLimits {
            minimum_terminal_retention: 1,
            ..small_limits(one_record_budget, 8)
        };
        let mut state = State {
            decisions: vec![oldest, newest.clone()],
            ..State::default()
        };
        assert!(compact_bounded(&mut state, limits).unwrap());
        assert_eq!(state.decisions, vec![newest]);

        let before = state.decisions.clone();
        let impossible = StoreLimits {
            max_serialized_bytes: one_record_budget - 1,
            ..limits
        };
        assert!(!compact_bounded(&mut state, impossible).unwrap());
        assert_eq!(state.decisions, before);
    }

    #[test]
    fn small_budget_fake_clock_bounds_all_terminal_kinds_after_restart() {
        let temp = tempfile::tempdir().unwrap();
        let limits = small_limits(12 * 1024, 4);
        let store = UserDecisionStore::with_limits(temp.path(), limits);
        let workspace = WorkspaceId::new();
        let epoch = fixed_now();

        for index in 0..60 {
            let mut decision = distinct(workspace);
            let now = epoch + chrono::Duration::seconds(index * 2);
            decision.created_at = now;
            let id = decision.decision_id;
            match index % 3 {
                0 => {
                    store.create(decision).unwrap().unwrap();
                    store
                        .resolve(
                            workspace,
                            id,
                            UserDecisionAnswer::Option {
                                comment: None,
                                option_id: "a".into(),
                            },
                            now,
                        )
                        .unwrap()
                        .unwrap();
                    assert!(store.ack_event(id).unwrap());
                }
                1 => {
                    store.create(decision).unwrap().unwrap();
                    store
                        .terminal(workspace, id, UserDecisionStatus::Cancelled, now)
                        .unwrap()
                        .unwrap();
                }
                _ => {
                    decision.expires_at = Some(now + chrono::Duration::seconds(1));
                    store.create(decision).unwrap().unwrap();
                    assert_eq!(
                        store
                            .expire_due(now + chrono::Duration::seconds(1))
                            .unwrap(),
                        vec![id]
                    );
                }
            }
            assert!(std::fs::metadata(store.path()).unwrap().len() <= 12 * 1024);
        }

        let reopened = UserDecisionStore::with_limits(temp.path(), limits);
        let state = reopened.load().unwrap();
        assert_eq!(state.events, [] as [UserDecisionResolvedEvent; 0]);
        assert!(state.decisions.len() <= 4);
    }

    #[test]
    fn byte_pressure_never_discards_pending_or_unacknowledged_records() {
        let temp = tempfile::tempdir().unwrap();
        let mut awaited = item();
        awaited.created_at = fixed_now();
        awaited.idempotency_key = None;
        awaited.allow_freeform = true;
        let answer = UserDecisionAnswer::Freeform {
            text: "a".repeat(4 * 1024),
        };
        let mut resolved = awaited.clone();
        resolved.status = UserDecisionStatus::Resolved;
        resolved.answer = Some(answer.clone());
        resolved.resolved_at = Some(fixed_now());
        let expected = State {
            decisions: vec![resolved],
            events: vec![UserDecisionResolvedEvent {
                decision_id: awaited.decision_id,
                recipient: awaited.owner.caller.clone(),
                answer: answer.clone(),
                created_at: fixed_now(),
            }],
            expired_idempotency: KeyTombstones::default(),
            recovery_bytes: 0,
        };
        let budget = serialized_len(&expected).unwrap();
        let store = UserDecisionStore::with_limits(temp.path(), small_limits(budget, 8));
        // An existing undelivered legacy answer must remain protected as well.
        json_file::write_atomic(temp.path(), &store.path(), &expected).unwrap();
        let before = std::fs::read(store.path()).unwrap();

        let mut blocked = distinct(awaited.owner.workspace_id);
        blocked.created_at = fixed_now();
        assert_eq!(
            store.create(blocked.clone()).unwrap(),
            Err(UserDecisionError::CapacityReached)
        );
        assert_eq!(std::fs::read(store.path()).unwrap(), before);
        assert!(
            store
                .get(awaited.owner.workspace_id, awaited.decision_id)
                .unwrap()
                .is_some()
        );
        assert_eq!(store.events().unwrap().len(), 1);

        assert!(store.ack_event(awaited.decision_id).unwrap());
        store.create(blocked.clone()).unwrap().unwrap();
        assert_eq!(
            store.pending(blocked.owner.workspace_id).unwrap(),
            vec![blocked]
        );
    }

    #[test]
    fn malformed_tombstones_and_forged_pending_overflow_fail_closed() {
        let temp = tempfile::tempdir().unwrap();
        let store = UserDecisionStore::with_limits(temp.path(), small_limits(64 * 1024, 8));
        let malformed = State {
            expired_idempotency: KeyTombstones { words: vec![1] },
            ..State::default()
        };
        std::fs::write(store.path(), serde_json::to_vec(&malformed).unwrap()).unwrap();
        assert!(
            store
                .load()
                .unwrap_err()
                .to_string()
                .contains("resource policy")
        );

        let workspace = WorkspaceId::new();
        let overflow = State {
            decisions: vec![distinct(workspace), distinct(workspace)],
            ..State::default()
        };
        let strict = StoreLimits {
            pending_per_workspace: 1,
            ..small_limits(64 * 1024, 8)
        };
        let store = UserDecisionStore::with_limits(temp.path(), strict);
        std::fs::write(store.path(), serde_json::to_vec(&overflow).unwrap()).unwrap();
        assert!(
            store
                .load()
                .unwrap_err()
                .to_string()
                .contains("pending hard limit")
        );

        let mut root_owner = item().owner;
        root_owner.session_id = None;
        root_owner.caller.session_id = None;
        let mut root_tombstones = KeyTombstones::default();
        root_tombstones.insert(&root_owner, "root-key");
        assert!(root_tombstones.contains(&root_owner, "root-key"));
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_document_keeps_its_io_context() {
        use std::os::unix::fs::PermissionsExt as _;

        let temp = tempfile::tempdir().unwrap();
        let store = UserDecisionStore::new(temp.path());
        std::fs::write(store.path(), b"{}").unwrap();
        let mode = std::fs::metadata(store.path())
            .unwrap()
            .permissions()
            .mode();
        std::fs::set_permissions(store.path(), std::fs::Permissions::from_mode(0o000)).unwrap();
        let error = store.events().unwrap_err();
        std::fs::set_permissions(store.path(), std::fs::Permissions::from_mode(mode)).unwrap();
        assert!(format!("{error:#}").contains("failed to read"));
    }
    #[test]
    fn rich_decisions_persist_and_idempotency_includes_context_and_selection_mode() {
        use crate::domain::user_decision::{UserDecisionContext, UserDecisionSelectionMode};
        let dir = tempfile::tempdir().unwrap();
        let store = UserDecisionStore::new(dir.path());
        let mut request = item();
        request.allow_comment = true;
        request.selection_mode = UserDecisionSelectionMode::Multiple;
        request.context = vec![UserDecisionContext::Diagram {
            title: "Flow".into(),
            text: "A -> B".into(),
        }];
        request.idempotency_key = Some("rich".into());
        store.create(request.clone()).unwrap().unwrap();
        assert_eq!(store.create(request.clone()).unwrap().unwrap(), request);
        for changed in [
            {
                let mut next = request.clone();
                next.selection_mode = UserDecisionSelectionMode::Single;
                next
            },
            {
                let mut next = request.clone();
                next.context.clear();
                next
            },
        ] {
            assert_eq!(
                store.create(changed).unwrap(),
                Err(UserDecisionError::IdempotencyConflict)
            );
        }
        let workspace = request.owner.workspace_id;
        let answer = UserDecisionAnswer::Options {
            comment: Some("Only staging".into()),
            option_ids: vec![request.options[0].id.clone()],
        };
        store
            .resolve(workspace, request.decision_id, answer.clone(), Utc::now())
            .unwrap()
            .unwrap();
        let reopened = UserDecisionStore::new(dir.path());
        let restored = reopened
            .get(workspace, request.decision_id)
            .unwrap()
            .unwrap();
        assert_eq!(restored.answer, Some(answer));
        assert_eq!(restored.context, request.context);
    }
    #[test]
    fn decision_guidance_is_durable_and_changes_conflict_with_the_same_key() {
        use crate::domain::user_decision::{
            UserDecisionRecommendation, UserDecisionSelectionLimits, UserDecisionSelectionMode,
        };
        let dir = tempfile::tempdir().unwrap();
        let store = UserDecisionStore::new(dir.path());
        let mut request = item();
        request.selection_mode = UserDecisionSelectionMode::Multiple;
        request.selection_limits = Some(UserDecisionSelectionLimits { min: 1, max: 1 });
        request.recommendation = Some(UserDecisionRecommendation {
            option_ids: vec![request.options[0].id.clone()],
            reason: "Safer".into(),
        });
        request.idempotency_key = Some("guidance".into());
        request.allow_comment = true;
        request.require_confirmation = true;
        request.options[0].pros = vec!["Less work".into()];
        request.options[0].cons = vec!["Limited scope".into()];
        store.create(request.clone()).unwrap().unwrap();
        assert_eq!(store.create(request.clone()).unwrap().unwrap(), request);
        for changed in [
            {
                let mut next = request.clone();
                next.allow_comment = false;
                next
            },
            {
                let mut next = request.clone();
                next.require_confirmation = false;
                next
            },
            {
                let mut next = request.clone();
                next.options[0].pros = vec!["Other benefit".into()];
                next
            },
            {
                let mut next = request.clone();
                next.options[0].cons.clear();
                next
            },
            {
                let mut next = request.clone();
                next.selection_limits = None;
                next
            },
            {
                let mut next = request.clone();
                next.recommendation = None;
                next
            },
            {
                let mut next = request.clone();
                next.recommendation.as_mut().unwrap().reason = "Faster".into();
                next
            },
        ] {
            assert_eq!(
                store.create(changed).unwrap(),
                Err(UserDecisionError::IdempotencyConflict)
            );
        }
        let reopened = UserDecisionStore::new(dir.path());
        assert_eq!(
            reopened
                .get(request.owner.workspace_id, request.decision_id)
                .unwrap(),
            Some(request)
        );
    }
}
