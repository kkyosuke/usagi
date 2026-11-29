//! Git-backed inventory adapter for the pure cleanup planner.

use std::path::Path;

use anyhow::Result;

use super::{GitRunner, join_repository, list_worktrees, workspace_repositories};
use crate::usecase::clean::{
    ObservedBranch, ObservedWorktree, RepositoryInventory, managed_session_name,
};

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
    let probe = git.run(root, &["rev-parse", "--is-inside-work-tree", "--show-cdup"])?;
    let mut answers = probe.stdout.lines().map(str::trim);
    if !probe.success || answers.next() != Some("true") {
        return Ok(None);
    }
    // A nested directory is enumerated because it carries a `.git` entry, but
    // Git does not have to agree that the entry is a repository: for a broken
    // one it keeps looking upwards and answers for whichever repository
    // encloses the workspace. That repository is not part of this workspace,
    // so its branches are never judged against this workspace's sessions.
    if root != workspace && answers.next().is_some_and(|cdup| !cdup.is_empty()) {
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
