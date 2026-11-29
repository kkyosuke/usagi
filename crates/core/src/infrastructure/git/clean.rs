//! Inventory adapters for the pure cleanup planner: the Git observation of one
//! workspace, and the lifecycle documents of the workspaces that share its
//! repositories.

use std::path::Path;

use anyhow::Result;

use super::{
    GitRunner, RepositoryResolution, join_repository, list_worktrees, resolve_repository,
    workspace_repositories,
};
use crate::infrastructure::store::lifecycle::DaemonLifecycleStore;
use crate::infrastructure::workspace_state;
use crate::usecase::clean::{
    DaemonWorkspaceData, ObservedBranch, ObservedWorktree, RepositoryInventory,
    managed_session_name,
};

/// Read the lifecycle of every other adopted workspace that can keep session
/// branches in a repository of `workspace`, whose own state subtree is
/// `state_dir`.
///
/// A repository can be reached by more than one workspace: a mirror workspace
/// and a workspace opened on one of the repositories it contains, or a
/// workspace root nested inside a repository. Such workspaces always lie on one
/// ancestor chain with `workspace`, so every other adopted workspace is left
/// unread. The daemon feeds the result to the planner beside its own lifecycle,
/// which is what keeps it from reclaiming a branch that a session of another
/// workspace still owns — whether or not this daemon holds that workspace.
///
/// A document that is missing or cannot be read yields `sessions: None`. The
/// planner then withholds the branches of every repository that workspace
/// reaches, instead of treating the missing evidence as "no sessions".
///
/// # Errors
///
/// Returns an error when the adopted workspaces cannot be enumerated.
pub fn related_workspace_lifecycles(
    state_dir: &Path,
    workspace: &Path,
) -> Result<Vec<DaemonWorkspaceData>> {
    Ok(workspace_state::siblings(state_dir)?
        .into_iter()
        .filter(|state| {
            state.root() != workspace
                && (state.root().starts_with(workspace) || workspace.starts_with(state.root()))
        })
        .map(|state| DaemonWorkspaceData {
            root: state.root().to_path_buf(),
            dir: state.dir().to_path_buf(),
            // Only Git candidates are planned from this view, so whether the
            // other root still exists is not observed here.
            root_exists: true,
            sessions: DaemonLifecycleStore::new(state.dir())
                .session_names()
                .ok()
                .flatten(),
        })
        .collect())
}

/// Observe the managed worktree and branch namespace of every repository that
/// makes up one workspace.
///
/// Both the standalone CLI and the running daemon use this adapter, so cleanup
/// classification cannot drift between the offline and daemon-owned surfaces.
/// The repositories are the ones session teardown visits
/// ([`workspace_repositories`]): the workspace root itself, or, when the root is
/// not a repository, each repository it contains. A `usagi/<name>` branch that a
/// teardown left behind in one of those is therefore always observed here.
///
/// # Errors
///
/// Returns the first enumeration or Git observation failure. A path outside a
/// Git worktree contributes nothing rather than an empty, cleanup-authorizing
/// inventory.
pub fn observe_workspace(
    git: &dyn GitRunner,
    workspace: &Path,
) -> Result<Vec<RepositoryInventory>> {
    let mut repositories = Vec::new();
    for relative in workspace_repositories(workspace)? {
        let root = join_repository(workspace, &relative);
        repositories.extend(observe_repository(git, workspace, &root)?);
    }
    Ok(repositories)
}

fn observe_repository(
    git: &dyn GitRunner,
    workspace: &Path,
    root: &Path,
) -> Result<Option<RepositoryInventory>> {
    // A nested directory is enumerated because it carries a `.git` entry, but
    // Git does not have to agree that the entry is a repository: for a broken
    // one it answers for whichever repository encloses the workspace. That
    // repository is not part of this workspace, so its branches are never
    // judged against this workspace's sessions. The workspace root itself is
    // addressed as the user opened it.
    let resolution = resolve_repository(git, root)?;
    if resolution == RepositoryResolution::Unresolved
        || (resolution == RepositoryResolution::Enclosed && root != workspace)
    {
        return Ok(None);
    }
    let mut worktrees = Vec::new();
    for worktree in list_worktrees(git, root)? {
        // Keep every checkout as branch-ownership evidence, without inspecting
        // files outside the managed session directory.
        let dirty = if managed_session_name(workspace, root, &worktree.path).is_some() {
            let status = git.run(&worktree.path, &["status", "--porcelain"])?;
            !status.success || !status.stdout.trim().is_empty() || worktree.branch.is_none()
        } else {
            true
        };
        worktrees.push(ObservedWorktree {
            path: worktree.path,
            dirty,
            branch: worktree.branch,
        });
    }
    let refs = git.run(
        root,
        &[
            "for-each-ref",
            "--format=%(refname:short)",
            "refs/heads/usagi/",
        ],
    )?;
    if !refs.success {
        anyhow::bail!("git branch inventory failed: {}", refs.stderr.trim());
    }
    let mut branches = Vec::new();
    for name in refs
        .stdout
        .lines()
        .map(str::trim)
        .filter(|name| !name.is_empty())
    {
        let merged = git
            .run(root, &["merge-base", "--is-ancestor", name, "HEAD"])?
            .success;
        branches.push(ObservedBranch {
            name: name.to_owned(),
            merged,
        });
    }
    Ok(Some(RepositoryInventory {
        root: root.to_path_buf(),
        workspace: workspace.to_path_buf(),
        worktrees,
        branches,
    }))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::path::Path;

    use chrono::{TimeZone, Utc};

    use super::related_workspace_lifecycles;
    use crate::domain::id::{DaemonGeneration, OperationId, WorkspaceId};
    use crate::domain::session_lifecycle::{
        LifecycleEvent, OperationJournal, OperationStatus, WorkspaceLifecycleState,
    };
    use crate::infrastructure::store::lifecycle::DaemonLifecycleStore;
    use crate::infrastructure::workspace_state;

    /// Adopt `root` below `daemon_dir` and register `sessions` in its lifecycle.
    fn adopt(daemon_dir: &Path, root: &str, sessions: &[&str]) -> workspace_state::WorkspaceState {
        let now = Utc.with_ymd_and_hms(2026, 7, 12, 0, 0, 0).unwrap();
        let state = workspace_state::resolve(daemon_dir, Path::new(root)).unwrap();
        let store = DaemonLifecycleStore::new(state.dir());
        store
            .initialize(
                &WorkspaceLifecycleState::new(WorkspaceId::new(), now),
                Path::new(root),
            )
            .unwrap();
        let daemon = DaemonGeneration::new();
        for name in sessions {
            let operation = OperationJournal {
                operation_id: OperationId::new(),
                owner_daemon_generation: daemon,
                status: OperationStatus::Accepted,
                execution_attempt: 1,
                progress_revision: 0,
                semantic_key: format!("create:{name}"),
            };
            let event = LifecycleEvent::ReserveCreate {
                name: (*name).to_owned(),
                role_id: None,
                parent_session_id: None,
                creator_agent_id: None,
                creator_continuation: None,
                operation,
            };
            store.apply(daemon, event, now).unwrap();
        }
        state
    }

    #[test]
    fn only_workspaces_on_the_same_ancestor_chain_are_read_and_unreadable_ones_stay_unknown() {
        let daemon = tempfile::tempdir_in("/tmp").unwrap();
        let own = adopt(daemon.path(), "/ws/alpha", &["own"]);
        adopt(daemon.path(), "/ws", &["live", "other"]);
        adopt(daemon.path(), "/ws/alpha/sub", &[]);
        // Neither contains `/ws/alpha` nor lies inside it.
        adopted_elsewhere(daemon.path());
        // Adopted, but its lifecycle document was never written.
        workspace_state::resolve(daemon.path(), Path::new("/ws/alpha/missing")).unwrap();
        let corrupt =
            workspace_state::resolve(daemon.path(), Path::new("/ws/alpha/corrupt")).unwrap();
        std::fs::write(
            DaemonLifecycleStore::new(corrupt.dir()).state_path(),
            "{ not json",
        )
        .unwrap();

        let related = related_workspace_lifecycles(own.dir(), Path::new("/ws/alpha")).unwrap();
        let names = |names: &[&str]| {
            Some(
                names
                    .iter()
                    .map(|name| (*name).to_owned())
                    .collect::<BTreeSet<_>>(),
            )
        };
        assert_eq!(
            related
                .iter()
                .map(|data| (data.root.to_str().unwrap(), data.sessions.clone()))
                .collect::<Vec<_>>(),
            [
                ("/ws", names(&["live", "other"])),
                ("/ws/alpha/corrupt", None),
                ("/ws/alpha/missing", None),
                ("/ws/alpha/sub", names(&[])),
            ]
        );
        assert!(related.iter().all(|data| data.root_exists));
        assert_eq!(related[1].dir, corrupt.dir());
    }

    fn adopted_elsewhere(daemon_dir: &Path) {
        adopt(daemon_dir, "/ws/beta", &["unrelated"]);
        adopt(daemon_dir, "/ws/alpha-2", &["sibling"]);
    }

    #[test]
    fn an_unreadable_state_container_is_an_error_rather_than_no_other_workspace() {
        let daemon = tempfile::tempdir_in("/tmp").unwrap();
        let container = daemon.path().join("not-a-directory");
        std::fs::write(&container, "").unwrap();
        let error =
            related_workspace_lifecycles(&container.join("own"), Path::new("/ws")).unwrap_err();
        assert!(format!("{error:#}").contains("could not read"), "{error:#}");
    }
}
