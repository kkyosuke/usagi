//! Inventory adapters for the pure cleanup planner: the Git observation of one
//! workspace, and the lifecycle documents of the workspaces that share its
//! repositories.

use std::path::Path;

use anyhow::{Context, Result};

use super::worktree::merged_into_head;
use super::{
    GitRunner, RepositoryResolution, join_repository, list_worktrees, repository_anchor,
    workspace_repositories,
};
use crate::infrastructure::store::lifecycle::DaemonLifecycleStore;
use crate::infrastructure::workspace_state;
use crate::usecase::clean::{
    DaemonWorkspaceData, ObservedBranch, ObservedWorktree, RepositoryInventory,
    managed_session_name,
};

/// Read what the adopted workspace `state` registers, as the cross-workspace
/// branch protection needs it.
///
/// A missing document registers nothing. A document that cannot be read is
/// marked [`DaemonWorkspaceData::unreadable`]: the planner then withholds the
/// branches of every repository that workspace reaches, instead of treating
/// the missing evidence as "no sessions". Whether the workspace root is still
/// there is observed too, because a workspace that is gone has no session left
/// to protect.
#[must_use]
pub fn workspace_lifecycle(state: &workspace_state::WorkspaceState) -> DaemonWorkspaceData {
    let sessions = DaemonLifecycleStore::new(state.dir()).session_names();
    DaemonWorkspaceData {
        root: state.root().to_path_buf(),
        dir: state.dir().to_path_buf(),
        // Only a definite "not found" proves the root is gone. A broken
        // symlink or an unreadable ancestor may still be a workspace.
        root_exists: !std::fs::symlink_metadata(state.root())
            .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound),
        unreadable: sessions.is_err(),
        sessions: sessions.ok().flatten(),
    }
}

/// Read the lifecycle of every other adopted workspace that can keep session
/// branches in a repository of `workspace`, whose own state subtree is
/// `state_dir`.
///
/// A repository can be reached by more than one workspace: a mirror workspace
/// and a workspace opened on one of the repositories it contains, a workspace
/// root nested inside a repository, or sibling subdirectories opened as
/// separate workspaces inside the same enclosing repository. Anchoring on the
/// nearest enclosing repository root ([`repository_anchor`]) includes every
/// workspace sharing that repository while leaving unrelated workspaces unread.
/// The daemon feeds the result to the planner beside its own lifecycle, which
/// is what keeps it from reclaiming a branch that a session of another
/// workspace still owns — whether or not this daemon holds that workspace.
///
/// # Errors
///
/// Returns an error when the repository anchor cannot be resolved via Git or
/// the adopted workspaces cannot be enumerated.
pub fn related_workspace_lifecycles(
    git: &dyn GitRunner,
    state_dir: &Path,
    workspace: &Path,
) -> Result<Vec<DaemonWorkspaceData>> {
    let anchor = repository_anchor(git, workspace)?;
    Ok(workspace_state::siblings(state_dir)?
        .into_iter()
        .filter(|state| {
            state.root() != workspace
                && (state.root().starts_with(&anchor) || anchor.starts_with(state.root()))
        })
        .map(|state| workspace_lifecycle(&state))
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
    let (resolution, toplevel) = super::workspace_repositories::probe_repository(git, root)?;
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
    Ok(Some(RepositoryInventory {
        root: root.to_path_buf(),
        workspace: workspace.to_path_buf(),
        enclosing_root: (resolution == RepositoryResolution::Enclosed).then_some(toplevel),
        worktrees,
        branches: observe_branches(git, root)?,
    }))
}

fn observe_branches(git: &dyn GitRunner, root: &Path) -> Result<Vec<ObservedBranch>> {
    let refs = git.run(
        root,
        &[
            "for-each-ref",
            "--format=%(objectname) %(refname)",
            "refs/heads/usagi/",
        ],
    )?;
    if !refs.success {
        anyhow::bail!("git branch inventory failed: {}", refs.stderr.trim());
    }
    let mut branches = Vec::new();
    if refs.stdout.is_empty() {
        return Ok(branches);
    }
    // Read the exact checkout HEAD once for this repository. Each branch's
    // exact object ID is already part of the inventory.
    let head = git.run(root, &["show-ref", "--verify", "--hash", "--", "HEAD"])?;
    if !head.success || !head.stderr.trim().is_empty() {
        anyhow::bail!(
            "git branch inventory failed to verify HEAD: {}",
            head.stderr.trim()
        );
    }
    for line in refs.stdout.lines().filter(|line| !line.is_empty()) {
        let (tip, reference) = line
            .split_once(' ')
            .context("git branch inventory failed: missing object ID")?;
        // Git shortens ambiguous names to heads/usagi/..., and lossy UTF-8
        // decoding can substitute a different branch. Keep the exact local ref.
        let name = reference
            .strip_prefix("refs/heads/")
            .filter(|name| {
                name.starts_with("usagi/") && !name.contains(char::REPLACEMENT_CHARACTER)
            })
            .context("git branch inventory failed: could not identify an exact session branch")?;
        if let Some(merged) = merged_into_head(git, root, reference, tip, head.stdout.trim_end())? {
            branches.push(ObservedBranch {
                name: name.to_owned(),
                merged,
            });
        }
    }
    Ok(branches)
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

        let related =
            related_workspace_lifecycles(&RealGit, own.dir(), Path::new("/ws/alpha")).unwrap();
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
                .map(|data| (
                    data.root.to_str().unwrap(),
                    data.sessions.clone(),
                    data.unreadable
                ))
                .collect::<Vec<_>>(),
            [
                ("/ws", names(&["live", "other"]), false),
                ("/ws/alpha/corrupt", None, true),
                // Absent is not unreadable: nothing was ever registered there.
                ("/ws/alpha/missing", None, false),
                ("/ws/alpha/sub", names(&[]), false),
            ]
        );
        // None of these roots is on disk.
        assert!(related.iter().all(|data| !data.root_exists));
        assert_eq!(related[1].dir, corrupt.dir());

        // A root that is there — even as a symlink to nothing — still exists.
        let present = daemon.path().join("present");
        std::fs::create_dir(&present).unwrap();
        let state = workspace_state::resolve(daemon.path(), &present).unwrap();
        std::fs::rename(&present, daemon.path().join("previous")).unwrap();
        std::os::unix::fs::symlink(daemon.path().join("nowhere"), &present).unwrap();
        // A dangling link cannot be adopted, but its existence still protects
        // branches that could belong to the previously registered workspace.
        assert!(workspace_state::resolve(daemon.path(), &present).is_err());
        let data = super::workspace_lifecycle(&state);
        assert!(data.root_exists && !data.unreadable && data.sessions.is_none());
    }

    #[test]
    fn branch_inventory_stops_when_head_cannot_be_verified() {
        use crate::infrastructure::git::testkit::{FakeGitRunner, fail, ok};

        let tip = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let mut warned = ok(tip);
        warned.stderr = "warning: ambiguous HEAD\n".into();
        for head in [fail(""), warned] {
            let git = FakeGitRunner::new(vec![ok(&format!("{tip} refs/heads/usagi/x\n")), head]);
            let error = super::observe_branches(&git, Path::new("/repo"))
                .unwrap_err()
                .to_string();
            assert!(error.contains("failed to verify HEAD"), "{error}");
            let calls = git.calls.borrow();
            assert_eq!(calls.len(), 2);
            assert_eq!(calls[1], ["show-ref", "--verify", "--hash", "--", "HEAD"]);
        }
    }

    struct RealGit;

    impl crate::infrastructure::git::GitRunner for RealGit {
        fn run(
            &self,
            repo: &Path,
            args: &[&str],
        ) -> anyhow::Result<crate::infrastructure::git::GitOutput> {
            let output = crate::infrastructure::git::confined_git_command(repo)
                .args(args)
                .output()?;
            Ok(crate::infrastructure::git::GitOutput {
                success: output.status.success(),
                stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            })
        }
    }

    /// A cache or vendored directory may carry an empty `.git` file or
    /// directory. Git fails below the first and answers for the enclosing
    /// repository below the second; neither is a repository of the workspace,
    /// so the inventory holds only the real one.
    #[test]
    fn an_empty_git_marker_in_a_mirror_workspace_is_not_inventoried() {
        use crate::infrastructure::git::GitRunner as _;

        let temp = tempfile::tempdir().unwrap();
        let enclosing = temp.path().canonicalize().unwrap();
        let workspace = enclosing.join("ws");
        let app = workspace.join("app");
        std::fs::create_dir_all(&app).unwrap();
        for repository in [&enclosing, &app] {
            for args in [
                &["init", "-q", "-b", "main"][..],
                &["config", "user.name", "Clean"],
                &["config", "user.email", "clean@example.com"],
                &["config", "commit.gpgsign", "false"],
                &["commit", "-q", "--allow-empty", "-m", "root"],
                &["branch", "usagi/gone"],
            ] {
                let output = RealGit.run(repository, args).unwrap();
                assert!(output.success, "git {args:?}: {}", output.stderr);
            }
        }
        std::fs::create_dir_all(workspace.join("cache")).unwrap();
        std::fs::write(workspace.join("cache/.git"), "").unwrap();
        std::fs::create_dir_all(workspace.join("vendor/.git")).unwrap();

        let observed = super::observe_workspace(&RealGit, &workspace).unwrap();
        assert_eq!(
            observed
                .iter()
                .map(|repository| repository.root.as_path())
                .collect::<Vec<_>>(),
            [app.as_path()]
        );
        assert_eq!(observed[0].branches.len(), 1);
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
            related_workspace_lifecycles(&RealGit, &container.join("own"), Path::new("/ws"))
                .unwrap_err();
        assert!(format!("{error:#}").contains("could not read"), "{error:#}");
    }

    #[test]
    fn sibling_subdirectories_in_a_monorepo_discover_each_other_and_record_enclosing_root() {
        use crate::infrastructure::git::GitRunner as _;

        let temp = tempfile::tempdir().unwrap();
        let monorepo = temp.path().canonicalize().unwrap().join("monorepo");
        let frontend = monorepo.join("frontend");
        let backend = monorepo.join("backend");
        let unrelated = temp.path().canonicalize().unwrap().join("unrelated");
        std::fs::create_dir_all(&frontend).unwrap();
        std::fs::create_dir_all(&backend).unwrap();
        std::fs::create_dir_all(&unrelated).unwrap();

        for args in [
            &["init", "-q", "-b", "main"][..],
            &["config", "user.name", "Clean"],
            &["config", "user.email", "clean@example.com"],
            &["config", "commit.gpgsign", "false"],
            &["commit", "-q", "--allow-empty", "-m", "root"],
            &["branch", "usagi/backend-live"],
        ] {
            let output = RealGit.run(&monorepo, args).unwrap();
            assert!(output.success, "git {args:?}: {}", output.stderr);
        }

        let daemon = tempfile::tempdir_in("/tmp").unwrap();
        let front_state = adopt(daemon.path(), frontend.to_str().unwrap(), &["front-live"]);
        adopt(daemon.path(), backend.to_str().unwrap(), &["backend-live"]);
        adopt(daemon.path(), unrelated.to_str().unwrap(), &["elsewhere"]);

        let related = related_workspace_lifecycles(&RealGit, front_state.dir(), &frontend).unwrap();
        assert_eq!(related.len(), 1);
        assert_eq!(related[0].root, backend);
        assert_eq!(
            related[0].sessions,
            Some(BTreeSet::from(["backend-live".to_owned()]))
        );

        // Even when `frontend` carries a stray empty `.git/` directory that Git
        // ignores while resolving upwards to `monorepo`, sibling discovery and
        // observation still agree on `monorepo`.
        std::fs::create_dir_all(frontend.join(".git")).unwrap();
        let related_with_stray =
            related_workspace_lifecycles(&RealGit, front_state.dir(), &frontend).unwrap();
        assert_eq!(related_with_stray.len(), 1);
        assert_eq!(related_with_stray[0].root, backend);

        let observed = super::observe_workspace(&RealGit, &frontend).unwrap();
        assert_eq!(observed.len(), 1);
        assert_eq!(observed[0].root, frontend);
        assert_eq!(observed[0].workspace, frontend);
        assert_eq!(observed[0].enclosing_root, Some(monorepo));
        assert_eq!(observed[0].branches.len(), 1);
    }
}
