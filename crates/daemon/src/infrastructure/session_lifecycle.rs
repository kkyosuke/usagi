//! File-backed lifecycle repository for a daemon-owned workspace.

use std::path::{Path, PathBuf};

use anyhow::Result;
use chrono::{DateTime, Utc};
use usagi_core::domain::id::{DaemonGeneration, WorkspaceId, WorktreeId};
use usagi_core::domain::session_lifecycle::{LifecycleEvent, WorkspaceLifecycleState};
use usagi_core::infrastructure::paths::project_data_dir;
use usagi_core::infrastructure::persistence::json_file;
use usagi_core::infrastructure::store::lifecycle::DaemonLifecycleStore;

use crate::usecase::session_runtime::SessionLifecycleRepository;

/// A single workspace's durable lifecycle document, bound by the composition root.
pub struct FileSessionLifecycle(DaemonLifecycleStore);

impl FileSessionLifecycle {
    #[must_use]
    pub fn new(state_dir: &Path) -> Self {
        Self(DaemonLifecycleStore::new(state_dir))
    }
}

impl SessionLifecycleRepository for FileSessionLifecycle {
    fn load_with_workspace(&self) -> Result<Option<(PathBuf, WorkspaceLifecycleState)>> {
        self.0.load_with_workspace()
    }

    fn initialize(&self, repository_root: &Path, now: DateTime<Utc>) -> Result<()> {
        let legacy = project_data_dir(repository_root).join("lifecycle-state.json");
        let state = json_file::read(&legacy)?
            .unwrap_or_else(|| WorkspaceLifecycleState::new(WorkspaceId::new(), now));
        self.0.initialize(&state, repository_root)?;
        // The shared document is now authoritative. Stale legacy data must not
        // block startup or be reimported if cleanup fails.
        let _ = std::fs::remove_file(&legacy);
        Ok(())
    }

    fn ensure_root_worktree_id(&self) -> Result<WorktreeId> {
        self.0.ensure_root_worktree_id()
    }

    fn replace_if_revision(&self, revision: u64, state: &WorkspaceLifecycleState) -> Result<()> {
        self.0.replace_if_revision(revision, state)
    }

    fn apply(
        &self,
        daemon: DaemonGeneration,
        event: LifecycleEvent,
        now: DateTime<Utc>,
    ) -> Result<WorkspaceLifecycleState> {
        self.0.apply(daemon, event, now)
    }
}
