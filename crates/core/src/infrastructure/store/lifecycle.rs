//! Durable persistence boundary for daemon-owned lifecycle state.
//!
//! Clients never receive this store: they submit commands to the daemon, which
//! serializes reducer application under this store's lock.

use std::path::{Path, PathBuf};

use anyhow::{Result, bail};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::domain::id::{DaemonGeneration, WorktreeId};
use crate::domain::session_lifecycle::{LifecycleEvent, WorkspaceLifecycleState, reduce};
use crate::infrastructure::persistence::{json_file, store_lock::StoreLock};

const STATE_FILE: &str = "sessions.json";

/// The complete durable state owned by one shared daemon.
///
/// Keeping the repository binding and lifecycle state in one envelope makes
/// their relationship atomic: a crash cannot publish one without the other.
///
/// `root_worktree_id` is the durable incarnation of the workspace-root checkout.
/// It is a real, never-reused identity (not derived from a name or path) so a
/// workspace-root terminal/agent can be fenced exactly like a session one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct PersistedLifecycle<S = WorkspaceLifecycleState> {
    repository_root: PathBuf,
    /// Absent only in stores written before workspace-root scope existed; the
    /// daemon backfills it once on open via [`DaemonLifecycleStore::ensure_root_worktree_id`].
    #[serde(default)]
    root_worktree_id: Option<WorktreeId>,
    state: S,
}

/// A state store intended solely for the daemon command handler.
pub struct DaemonLifecycleStore {
    dir: PathBuf,
}

impl DaemonLifecycleStore {
    #[must_use]
    pub fn new(dir: &Path) -> Self {
        Self { dir: dir.into() }
    }
    #[must_use]
    pub fn state_path(&self) -> PathBuf {
        self.dir.join(STATE_FILE)
    }
    /// # Errors
    /// Returns an error when the durable state cannot be read.
    pub fn load(&self) -> Result<Option<WorkspaceLifecycleState>> {
        Ok(self.load_persisted()?.map(|persisted| persisted.state))
    }
    /// The names of every session the document registers, for a reader that
    /// only has to know which `usagi/<name>` branches are spoken for. `None`
    /// means the document does not exist.
    ///
    /// # Errors
    /// Returns an error when the durable state cannot be read.
    pub fn session_names(&self) -> Result<Option<std::collections::BTreeSet<String>>> {
        Ok(self.load()?.map(|state| {
            state
                .sessions
                .into_iter()
                .map(|session| session.name)
                .collect()
        }))
    }
    /// # Errors
    /// Returns an error when the shared lifecycle record cannot be read.
    pub fn load_with_workspace(&self) -> Result<Option<(PathBuf, WorkspaceLifecycleState)>> {
        Ok(self
            .load_persisted()?
            .map(|persisted| (persisted.repository_root, persisted.state)))
    }
    /// Atomically applies an event after checking that the daemon owns any newly accepted operation.
    ///
    /// # Errors
    /// Returns an error for an ownership mismatch, reducer rejection, lock failure, or failed write.
    pub fn apply(
        &self,
        daemon: DaemonGeneration,
        event: LifecycleEvent,
        now: DateTime<Utc>,
    ) -> Result<WorkspaceLifecycleState> {
        if let LifecycleEvent::ReserveCreate { operation, .. }
        | LifecycleEvent::BeginRemove { operation, .. } = &event
            && operation.owner_daemon_generation != daemon
        {
            bail!("operation is owned by another daemon generation");
        }
        let _lock = StoreLock::acquire(&self.dir)?;
        let mut persisted = self
            .load_persisted()?
            .ok_or_else(|| anyhow::anyhow!("lifecycle state has not been initialized"))?;
        reduce(&mut persisted.state, event, now).map_err(anyhow::Error::msg)?;
        json_file::write_atomic(&self.dir, &self.state_path(), &persisted)?;
        Ok(persisted.state)
    }
    /// # Errors
    /// Returns an error when the state cannot be durably initialized.
    pub fn initialize(
        &self,
        state: &WorkspaceLifecycleState,
        repository_root: &Path,
    ) -> Result<()> {
        state.validate().map_err(anyhow::Error::msg)?;
        let _lock = StoreLock::acquire(&self.dir)?;
        json_file::write_atomic(
            &self.dir,
            &self.state_path(),
            &PersistedLifecycle {
                repository_root: repository_root.into(),
                root_worktree_id: Some(WorktreeId::new()),
                state,
            },
        )
    }

    /// Returns the durable workspace-root worktree identity, generating and
    /// persisting one exactly once for a store written before workspace-root
    /// scope existed. The identity is stable across every later restart.
    ///
    /// # Errors
    ///
    /// Returns an error when the state is absent, cannot be locked, or written.
    pub fn ensure_root_worktree_id(&self) -> Result<WorktreeId> {
        let _lock = StoreLock::acquire(&self.dir)?;
        let mut persisted = self
            .load_persisted()?
            .ok_or_else(|| anyhow::anyhow!("lifecycle state has not been initialized"))?;
        if let Some(existing) = persisted.root_worktree_id {
            return Ok(existing);
        }
        let generated = WorktreeId::new();
        persisted.root_worktree_id = Some(generated);
        json_file::write_atomic(&self.dir, &self.state_path(), &persisted)?;
        Ok(generated)
    }

    /// Atomically replaces a state only when the revision observed by a caller
    /// is still current.  Recovery uses this instead of the lifecycle reducer:
    /// it has no worktree effect, but must preserve every existing record.
    ///
    /// # Errors
    ///
    /// Returns an error when the state is absent, changed concurrently, or
    /// cannot be written.
    pub fn replace_if_revision(
        &self,
        expected_revision: u64,
        state: &WorkspaceLifecycleState,
    ) -> Result<()> {
        state.validate().map_err(anyhow::Error::msg)?;
        let _lock = StoreLock::acquire(&self.dir)?;
        let persisted = self
            .load_persisted()?
            .ok_or_else(|| anyhow::anyhow!("lifecycle state has not been initialized"))?;
        if persisted.state.state_revision != expected_revision {
            bail!("lifecycle state changed during recovery");
        }
        json_file::write_atomic(
            &self.dir,
            &self.state_path(),
            &PersistedLifecycle {
                repository_root: persisted.repository_root,
                root_worktree_id: persisted.root_worktree_id,
                state,
            },
        )
    }

    fn load_persisted(&self) -> Result<Option<PersistedLifecycle>> {
        let persisted: Option<PersistedLifecycle> = json_file::read(&self.state_path())?;
        if let Some(persisted) = &persisted {
            persisted.state.validate().map_err(anyhow::Error::msg)?;
        }
        Ok(persisted)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::id::{OperationId, WorkspaceId};
    use crate::domain::session_lifecycle::{OperationJournal, OperationStatus};
    use chrono::TimeZone;
    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 7, 12, 0, 0, 0).unwrap()
    }
    #[test]
    fn daemon_owner_and_revisions_are_persisted() {
        let tmp = tempfile::tempdir().unwrap();
        let store = DaemonLifecycleStore::new(tmp.path());
        let daemon = DaemonGeneration::new();
        store
            .initialize(
                &WorkspaceLifecycleState::new(WorkspaceId::new(), now()),
                tmp.path(),
            )
            .unwrap();
        let operation = OperationJournal {
            operation_id: OperationId::new(),
            owner_daemon_generation: daemon,
            status: OperationStatus::Accepted,
            execution_attempt: 1,
            progress_revision: 0,
            semantic_key: "create:one".into(),
        };
        let saved = store
            .apply(
                daemon,
                LifecycleEvent::ReserveCreate {
                    name: "one".into(),
                    role_id: None,
                    parent_session_id: None,
                    creator_agent_id: None,
                    creator_continuation: None,
                    operation,
                },
                now(),
            )
            .unwrap();
        assert_eq!(saved.state_revision, 1);
        assert_eq!(store.load().unwrap().unwrap(), saved);
        assert_eq!(
            store.session_names().unwrap(),
            Some(["one".to_owned()].into())
        );
        let absent = DaemonLifecycleStore::new(&tmp.path().join("absent"));
        assert_eq!(absent.session_names().unwrap(), None);
    }
    #[test]
    fn another_daemon_cannot_accept_an_operation() {
        let tmp = tempfile::tempdir().unwrap();
        let store = DaemonLifecycleStore::new(tmp.path());
        let daemon = DaemonGeneration::new();
        store
            .initialize(
                &WorkspaceLifecycleState::new(WorkspaceId::new(), now()),
                tmp.path(),
            )
            .unwrap();
        let operation = OperationJournal {
            operation_id: OperationId::new(),
            owner_daemon_generation: DaemonGeneration::new(),
            status: OperationStatus::Accepted,
            execution_attempt: 1,
            progress_revision: 0,
            semantic_key: "create:one".into(),
        };
        assert!(
            store
                .apply(
                    daemon,
                    LifecycleEvent::ReserveCreate {
                        name: "one".into(),
                        role_id: None,
                        parent_session_id: None,
                        creator_agent_id: None,
                        creator_continuation: None,
                        operation
                    },
                    now()
                )
                .is_err()
        );
    }

    #[test]
    fn apply_rejects_an_uninitialized_store() {
        let tmp = tempfile::tempdir().unwrap();
        let store = DaemonLifecycleStore::new(tmp.path());
        let daemon = DaemonGeneration::new();
        let operation = OperationJournal {
            operation_id: OperationId::new(),
            owner_daemon_generation: daemon,
            status: OperationStatus::Accepted,
            execution_attempt: 1,
            progress_revision: 0,
            semantic_key: "create:one".into(),
        };
        assert!(
            store
                .apply(
                    daemon,
                    LifecycleEvent::ReserveCreate {
                        name: "one".into(),
                        role_id: None,
                        parent_session_id: None,
                        creator_agent_id: None,
                        creator_continuation: None,
                        operation,
                    },
                    now(),
                )
                .is_err()
        );
    }

    #[test]
    fn persists_workspace_and_session_state_in_one_shared_file() {
        let tmp = tempfile::tempdir().unwrap();
        let store = DaemonLifecycleStore::new(tmp.path());
        let root = Path::new("/tmp/repository");
        let state = WorkspaceLifecycleState::new(WorkspaceId::new(), now());
        store.initialize(&state, root).unwrap();

        assert_eq!(
            store.load_with_workspace().unwrap().map(|(root, _)| root),
            Some(root.into())
        );
        assert_eq!(store.state_path(), tmp.path().join(STATE_FILE));
        let owned = PersistedLifecycle {
            repository_root: root.into(),
            root_worktree_id: Some(store.ensure_root_worktree_id().unwrap()),
            state,
        };
        assert_eq!(
            std::fs::read_to_string(store.state_path()).unwrap(),
            format!("{}\n", serde_json::to_string_pretty(&owned).unwrap()),
            "borrowed writes preserve the owned persistence envelope"
        );
    }

    #[test]
    fn root_identity_backfill_and_revision_replace_are_atomic() {
        let tmp = tempfile::tempdir().unwrap();
        let store = DaemonLifecycleStore::new(tmp.path());
        assert!(
            store
                .ensure_root_worktree_id()
                .unwrap_err()
                .to_string()
                .contains("not been initialized")
        );
        let state = WorkspaceLifecycleState::new(WorkspaceId::new(), now());
        assert!(
            store
                .replace_if_revision(0, &state)
                .unwrap_err()
                .to_string()
                .contains("not been initialized")
        );

        let legacy = PersistedLifecycle {
            repository_root: PathBuf::from("/repository"),
            root_worktree_id: None,
            state: state.clone(),
        };
        json_file::write_atomic(tmp.path(), &store.state_path(), &legacy).unwrap();
        let generated = store.ensure_root_worktree_id().unwrap();
        assert_eq!(store.ensure_root_worktree_id().unwrap(), generated);

        assert!(
            store
                .replace_if_revision(state.state_revision + 1, &state)
                .unwrap_err()
                .to_string()
                .contains("changed during recovery")
        );
        let mut replacement = state;
        replacement.state_revision += 1;
        store.replace_if_revision(0, &replacement).unwrap();
        assert_eq!(store.load().unwrap(), Some(replacement));
        assert_eq!(store.ensure_root_worktree_id().unwrap(), generated);
    }

    #[test]
    fn every_durable_read_rejects_invalid_lifecycle_state() {
        let tmp = tempfile::tempdir().unwrap();
        let store = DaemonLifecycleStore::new(tmp.path());
        let mut state = WorkspaceLifecycleState::new(WorkspaceId::new(), now());
        state.sessions.push(
            crate::domain::session_lifecycle::ManagedSession::adopt_available(
                "../victim".into(),
                now(),
            ),
        );
        let persisted = PersistedLifecycle {
            repository_root: PathBuf::from("/repository"),
            root_worktree_id: Some(WorktreeId::new()),
            state,
        };
        json_file::write_atomic(tmp.path(), &store.state_path(), &persisted).unwrap();

        assert!(store.load().is_err());
        assert!(store.load_with_workspace().is_err());
        assert!(store.ensure_root_worktree_id().is_err());
        assert!(
            store
                .apply(
                    DaemonGeneration::new(),
                    LifecycleEvent::RequestCancel {
                        operation_id: OperationId::new(),
                    },
                    now(),
                )
                .is_err()
        );
        assert!(
            store
                .replace_if_revision(0, &WorkspaceLifecycleState::new(WorkspaceId::new(), now()),)
                .is_err()
        );
    }
}
