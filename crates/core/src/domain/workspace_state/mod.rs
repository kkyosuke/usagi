//! Repository-local compatibility state persisted at
//! `<repo>/.usagi/dev/state.json` in development mode.
//!
//! [`WorkspaceState`] retains the legacy session projection needed to locate
//! per-session scratchpads, plus the scratchpad attached to the workspace root
//! (`⌂ root`). It does **not** fully describe a workspace: production session
//! membership/lifecycle is daemon-owned, while Git status and PR state are
//! derived projections. The repository store
//! ([`crate::infrastructure::store::state`]) reads and writes this compatibility
//! document without promoting its session rows to lifecycle authority.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

use crate::domain::id::SessionId;
use crate::domain::note::Scratchpad;
use crate::domain::session::SessionRecord;

/// Legacy session/scratchpad compatibility state for one repository.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceState {
    /// Legacy session rows used for repository-local scratchpad lookup.
    /// Production lifecycle membership is not derived from this list. Empty (and
    /// omitted from the file) when none exist.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sessions: Vec<SessionRecord>,
    /// Scratchpads keyed by daemon-owned session incarnation. An empty entry
    /// records an explicit clear and prevents legacy notes from reappearing.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub session_notes: BTreeMap<SessionId, Scratchpad>,
    /// User-facing names keyed by session incarnation, independent of checkout names.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub session_display_names: BTreeMap<SessionId, String>,
    /// The note scratchpad attached to the workspace **root** — the same scratch
    /// space sessions carry, but for the workspace itself (the `⌂ root` row).
    /// Empty (the default) is omitted from the file.
    #[serde(default, skip_serializing_if = "Scratchpad::is_empty")]
    pub root_notes: Scratchpad,
    /// Timestamp ordering scratchpad and display-name updates across writers.
    pub updated_at: DateTime<Utc>,
}

impl WorkspaceState {
    /// A fresh, empty workspace state stamped `updated_at` with the current time.
    #[must_use]
    pub fn new() -> Self {
        Self::for_update(None, Utc::now())
    }

    /// Prepare an annotation write from the state read under the store lock.
    /// Writers can sample their clocks before acquiring the lock. Order their
    /// commits even if samples tie or regress, saturating at the last instant.
    #[must_use]
    pub fn for_update(previous: Option<Self>, now: DateTime<Utc>) -> Self {
        if let Some(mut state) = previous {
            let next = state
                .updated_at
                .checked_add_signed(chrono::Duration::nanoseconds(1))
                .unwrap_or(state.updated_at);
            state.updated_at = now.max(next);
            return state;
        }
        Self {
            sessions: Vec::new(),
            session_notes: BTreeMap::new(),
            session_display_names: BTreeMap::new(),
            root_notes: Scratchpad::default(),
            updated_at: now,
        }
    }
}

impl Default for WorkspaceState {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests;
