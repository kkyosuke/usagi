//! Git operations, behind an injected command seam.
//!
//! Every operation shells out to the system `git` binary (rather than linking a
//! git library) so the user's own git configuration is respected and the crate
//! stays dependency-light. The subprocess itself is the one piece of real IO, so
//! it is injected as a [`GitRunner`]: the operations here (such as `worktree` and `diff`)
//! take a `&dyn GitRunner` and stay pure and unit-testable, while the composition
//! root binds the real `git`-spawning implementation (mirroring the daemon's
//! `RecordFile` / `LivenessProbe` seams).
//!
//! Whoever spawns the binary builds the command through
//! [`confined_git_command`], which scopes the subprocess to a single repository:
//! the path alone does not, because git prefers the repository, index, object
//! database and configuration named by its environment ([`environment`]).

pub mod clean;
pub mod clone;
pub mod diff;
pub mod environment;
pub mod runner;
pub mod workspace_repositories;
pub mod worktree;

pub use clean::{observe_workspace, related_workspace_lifecycles, workspace_lifecycle};
pub use clone::clone;
pub use diff::{DiffStatus, diff_status};
pub use environment::{confine_git_environment, confined_git_command};
pub use runner::{GitOutput, GitRunner};
pub use workspace_repositories::{
    NESTED_REPOSITORY_PROBE, RepositoryResolution, is_linked_worktree, is_repo_root,
    is_stray_git_marker, is_unmirrored_entry, join_repository, nested_repository_refusal,
    repository_anchor, resolve_repository, workspace_checkouts, workspace_repositories,
    workspace_repositories_with_check,
};
pub use worktree::{
    WorktreeInfo, add_worktree, delete_branch, list_worktrees, remove_locked_worktree,
    remove_orphan_worktree, remove_worktree,
};

#[cfg(test)]
pub(crate) mod testkit {
    //! A fake [`GitRunner`](super::GitRunner) for unit tests: it returns queued
    //! [`GitOutput`](super::GitOutput)s and records the argument lists it was
    //! called with, so a test can drive every branch (success, a specific stderr)
    //! without a real repository.

    use super::runner::{GitOutput, GitRunner};
    use std::cell::RefCell;
    use std::path::Path;

    /// A git output with a zero exit status and the given stdout.
    pub fn ok(stdout: &str) -> GitOutput {
        GitOutput {
            success: true,
            stdout: stdout.to_owned(),
            stderr: String::new(),
        }
    }

    /// A git output with a non-zero exit status and the given stderr.
    pub fn fail(stderr: &str) -> GitOutput {
        GitOutput {
            success: false,
            stdout: String::new(),
            stderr: stderr.to_owned(),
        }
    }

    /// A fake runner that pops one queued response per call and records each
    /// invocation's arguments.
    pub struct FakeGitRunner {
        responses: RefCell<Vec<GitOutput>>,
        pub calls: RefCell<Vec<Vec<String>>>,
    }

    impl FakeGitRunner {
        /// A fake that will return `responses` in order, one per `run` call.
        pub fn new(responses: Vec<GitOutput>) -> Self {
            Self {
                responses: RefCell::new(responses),
                calls: RefCell::new(Vec::new()),
            }
        }
    }

    impl GitRunner for FakeGitRunner {
        fn run(&self, _repo: &Path, args: &[&str]) -> anyhow::Result<GitOutput> {
            self.calls
                .borrow_mut()
                .push(args.iter().map(|s| (*s).to_owned()).collect());
            Ok(self.responses.borrow_mut().remove(0))
        }
    }
}
