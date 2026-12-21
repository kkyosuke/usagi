//! A torn-down checkout can still have a live Git worktree registration.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use usagi_core::domain::id::{DaemonGeneration, OperationId, SessionId};
use usagi_core::domain::session_lifecycle::SessionBranchScope;
use usagi_core::infrastructure::git::{GitRunner, list_worktrees, observe_workspace};
use usagi_daemon::infrastructure::session_lifecycle::FileSessionLifecycle;
use usagi_daemon::infrastructure::session_worktree::{SystemGit, SystemSessionWorktreeIo};
use usagi_daemon::usecase::session_runtime::{
    SessionRuntime, SessionRuntimeError, SessionWorktreeIo, SharedSessionTeardown,
    WorktreeTeardown, perform_remove_with_merged_head,
};
use usagi_daemon::usecase::session_teardown::{
    PendingTeardown, TeardownEffect, TeardownSignal, drain_pending_teardowns,
};

struct Fixture {
    _temp: tempfile::TempDir,
    teardown: PendingTeardown,
    retained: BTreeSet<PathBuf>,
}

impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        fs::create_dir(root.join("data")).unwrap();
        let repository = root.join("repo");
        fs::create_dir(&repository).unwrap();
        for args in [
            vec!["init", "-q", "-b", "main"],
            vec!["config", "user.name", "Recovery"],
            vec!["config", "user.email", "recovery@example.com"],
            vec!["commit", "-q", "--allow-empty", "-m", "root"],
        ] {
            git_ok(&repository, &args);
        }
        let container = repository.join(".usagi/sessions");
        let session = container.join("refactor");
        SystemSessionWorktreeIo::unreported()
            .build_session_tree(&SystemGit, &repository, &session, "usagi/refactor", None)
            .unwrap();

        // A live sibling and an unrelated stale registration must both survive.
        let sibling = container.join("refactor-other");
        let stale = container.join("unrelated-stale");
        for (path, branch) in [
            (&sibling, "usagi/refactor-other"),
            (&stale, "usagi/unrelated-stale"),
        ] {
            SystemSessionWorktreeIo::unreported()
                .build_session_tree(&SystemGit, &repository, path, branch, None)
                .unwrap();
        }
        fs::remove_dir_all(&stale).unwrap();
        let retained = BTreeSet::from([repository.clone(), sibling, stale]);
        Self {
            _temp: temp,
            retained,
            teardown: PendingTeardown {
                session_id: SessionId::new(),
                operation_id: OperationId::new(),
                name: "refactor".into(),
                repository_root: repository,
                data_home: root.join("data"),
                session_container: container,
                session_root: session,
                force: false,
                delete_branch: true,
                branch_scope: SessionBranchScope::IncludeTemporary,
                branch_name: None,
                force_delete_branch: false,
                merged_head_oid: None,
            },
        }
    }

    // Reopen the durable state on every request, including after a failed
    // effect. Only the first open adopts the unowned checkout.
    fn remove_orphan(&self, payload: &Value) -> Result<Option<String>, SessionRuntimeError> {
        let runtime = Arc::new(Mutex::new(SessionRuntime::open_at(
            self.teardown.repository_root.clone(),
            FileSessionLifecycle::new(&self.teardown.data_home.join("state")),
            &self.teardown.data_home,
            DaemonGeneration::new(),
            SystemGit,
            SystemSessionWorktreeIo::unreported(),
        )?));
        perform_remove_with_merged_head(
            &runtime,
            &TeardownSignal::new(),
            &OperationId::new().to_string(),
            payload,
            None,
        )?;
        let drain = drain_pending_teardowns(
            &SharedSessionTeardown::new(runtime),
            &WorktreeTeardown::new(SystemGit, SystemSessionWorktreeIo::unreported()),
            &|| false,
        );
        assert!(!drain.retry_required);
        assert_eq!(drain.reports.len(), 1);
        assert_eq!(drain.reports[0].finalize_error, None);
        Ok(drain.reports[0].effect_error.clone())
    }

    fn paths(&self) -> BTreeSet<PathBuf> {
        list_worktrees(&SystemGit, &self.teardown.repository_root)
            .unwrap()
            .into_iter()
            .map(|worktree| worktree.path)
            .collect()
    }

    /// Push to a local bare repository so Git considers the branch fully
    /// merged into its upstream even while the workspace still lacks the tip.
    fn push_with_upstream(&self) {
        let session = &self.teardown.session_root;
        let remote = self.teardown.data_home.join("origin.git");
        let path = remote.to_str().unwrap();
        git_ok(session, &["init", "-q", "--bare", path]);
        git_ok(session, &["remote", "add", "origin", path]);
        git_ok(session, &["push", "-q", "-u", "origin", "HEAD"]);
        git_ok(
            session,
            &["merge-base", "--is-ancestor", "HEAD", "@{upstream}"],
        );
    }

    fn branch_exists(&self) -> bool {
        SystemGit
            .run(
                &self.teardown.repository_root,
                &["show-ref", "--verify", "refs/heads/usagi/refactor"],
            )
            .unwrap()
            .success
    }

    fn assert_recovered(&self) {
        let effect = WorktreeTeardown::new(SystemGit, SystemSessionWorktreeIo::unreported());
        effect.tear_down(&self.teardown).unwrap();
        assert!(!self.teardown.session_root.exists());
        assert!(!self.branch_exists());
        assert_eq!(self.paths(), self.retained);
        effect.tear_down(&self.teardown).unwrap();
        assert_eq!(self.paths(), self.retained);
    }
}

fn git_ok(repository: &Path, args: &[&str]) -> String {
    let output = SystemGit.run(repository, args).unwrap();
    assert!(output.success, "git {args:?}: {}", output.stderr);
    output.stdout.trim().to_owned()
}

#[test]
fn failed_orphan_removal_rechecks_local_work_and_never_targets_a_replacement_branch() {
    let fixture = Fixture::new();
    let repo = &fixture.teardown.repository_root;
    let session = &fixture.teardown.session_root;
    let path = session.to_str().unwrap();
    git_ok(session, &["switch", "-c", "usagi/retained"]);
    git_ok(repo, &["worktree", "lock", path]);
    assert!(
        fixture
            .remove_orphan(&json!({"name":"refactor"}))
            .unwrap()
            .is_some()
    );
    git_ok(repo, &["worktree", "unlock", path]);

    let purge = json!({"name":"refactor", "force":true, "purge_orphan":true});
    // A partial teardown can leave files after removing the Git marker.
    // Uncertainty must not be presented as evidence of a branch switch.
    let marker = session.join(".git");
    let saved_marker = session.join("saved-gitfile");
    fs::rename(&marker, &saved_marker).unwrap();
    assert!(matches!(
        fixture.remove_orphan(&purge),
        Err(SessionRuntimeError::OrphanRecoveryBlocked(message))
            if message.contains("could not verify the original branch")
    ));
    fs::rename(saved_marker, marker).unwrap();

    git_ok(session, &["switch", "-c", "usagi/replacement"]);
    assert!(matches!(
        fixture.remove_orphan(&purge),
        Err(SessionRuntimeError::OrphanRecoveryBlocked(message))
            if message.contains("branch changed")
    ));
    git_ok(session, &["switch", "usagi/retained"]);
    let notes = session.join("notes");
    fs::write(&notes, "new local work").unwrap();
    assert!(matches!(
        fixture.remove_orphan(&json!({"name":"refactor", "force":true})),
        Err(SessionRuntimeError::OrphanRecoveryBlocked(_))
    ));
    assert_eq!(fs::read_to_string(&notes).unwrap(), "new local work");

    assert_eq!(fixture.remove_orphan(&purge).unwrap(), None);
    assert_eq!(fixture.paths(), fixture.retained);
    git_ok(
        repo,
        &["show-ref", "--verify", "refs/heads/usagi/replacement"],
    );
    assert!(!fixture.branch_exists());
    assert!(
        !SystemGit
            .run(repo, &["show-ref", "--verify", "refs/heads/usagi/retained"])
            .unwrap()
            .success
    );
}

#[test]
fn retry_after_checkout_removal_keeps_the_orphan_branch_but_requires_fresh_confirmation() {
    let fixture = Fixture::new();
    let repo = &fixture.teardown.repository_root;
    let session = &fixture.teardown.session_root;
    git_ok(session, &["switch", "-c", "usagi/retained"]);
    git_ok(session, &["commit", "--allow-empty", "-m", "unmerged"]);
    let lock = repo.join(".git/refs/heads/usagi/retained.lock");
    fs::write(&lock, "").unwrap();
    let purge = json!({"name":"refactor", "force":true, "purge_orphan":true});
    assert!(fixture.remove_orphan(&purge).unwrap().is_some());
    assert!(!session.exists());
    fs::remove_file(lock).unwrap();

    // Plain worktree force must use Git's safe -d for the original branch.
    let error = fixture
        .remove_orphan(&json!({"name":"refactor","force":true}))
        .unwrap()
        .unwrap();
    assert!(error.contains("not fully merged"), "{error}");
    git_ok(repo, &["show-ref", "--verify", "refs/heads/usagi/retained"]);

    let confirmed = json!({"name":"refactor","force":true,"force_delete_branch":true});
    assert_eq!(fixture.remove_orphan(&confirmed).unwrap(), None);
    assert_eq!(fixture.paths(), fixture.retained);
    assert!(!fixture.branch_exists());
    assert!(
        !SystemGit
            .run(repo, &["show-ref", "--verify", "refs/heads/usagi/retained"])
            .unwrap()
            .success
    );
}

#[test]
fn retry_reclaims_the_registration_when_the_git_file_is_gone() {
    let fixture = Fixture::new();
    fs::remove_file(fixture.teardown.session_root.join(".git")).unwrap();
    fs::write(
        fixture.teardown.session_root.join("remaining-build-output"),
        b"partial",
    )
    .unwrap();
    assert!(fixture.paths().contains(&fixture.teardown.session_root));
    fixture.assert_recovered();
}

#[test]
fn retry_reclaims_the_registration_when_the_checkout_is_gone() {
    let fixture = Fixture::new();
    fs::remove_dir_all(&fixture.teardown.session_root).unwrap();
    assert!(fixture.paths().contains(&fixture.teardown.session_root));
    fixture.assert_recovered();
}

#[test]
fn stale_owner_gitfile_is_terminal_for_temporary_branch_cleanup() {
    let fixture = Fixture::new();
    let root = &fixture.teardown.repository_root;
    // Simulate an owner checkout whose worktree metadata has already gone.
    fs::remove_dir_all(root.join(".git")).unwrap();
    fs::write(root.join(".git"), "gitdir: missing-owner-metadata\n").unwrap();
    WorktreeTeardown::new(SystemGit, SystemSessionWorktreeIo::unreported())
        .tear_down(&fixture.teardown)
        .unwrap();
    assert!(!fixture.teardown.session_root.exists());
}

#[test]
fn registration_recovery_still_protects_unmerged_commits() {
    let mut fixture = Fixture::new();
    git_ok(
        &fixture.teardown.session_root,
        &["commit", "-q", "--allow-empty", "-m", "unmerged work"],
    );
    fs::remove_dir_all(&fixture.teardown.session_root).unwrap();
    let effect = WorktreeTeardown::new(SystemGit, SystemSessionWorktreeIo::unreported());
    let error = effect.tear_down(&fixture.teardown).unwrap_err();
    assert!(error.contains("not fully merged"), "{error}");
    assert!(fixture.branch_exists());
    assert_eq!(fixture.paths(), fixture.retained);

    fixture.teardown.force = true;
    fixture.teardown.force_delete_branch = true;
    fixture.assert_recovered();
}

#[test]
fn registration_failure_keeps_the_branch_until_retry_can_remove_it() {
    let fixture = Fixture::new();
    let repository = &fixture.teardown.repository_root;
    let session = fixture.teardown.session_root.to_str().unwrap();
    git_ok(repository, &["worktree", "lock", "--", session]);
    fs::remove_dir_all(&fixture.teardown.session_root).unwrap();

    let error = WorktreeTeardown::new(SystemGit, SystemSessionWorktreeIo::unreported())
        .tear_down(&fixture.teardown)
        .unwrap_err();
    assert!(error.contains("git worktree remove failed"), "{error}");
    assert!(fixture.branch_exists());
    assert!(fixture.paths().contains(&fixture.teardown.session_root));

    git_ok(repository, &["worktree", "unlock", "--", session]);
    fixture.assert_recovered();
}

#[test]
fn teardown_removes_only_local_branches_in_the_session_temporary_namespace() {
    let fixture = Fixture::new();
    let repo = &fixture.teardown.repository_root;
    let session = &fixture.teardown.session_root;
    git_ok(session, &["switch", "-c", "usagi-tmp/refactor/checked-out"]);
    git_ok(session, &["branch", "usagi-tmp/refactor/unused/nested"]);
    git_ok(session, &["branch", "feature/keep"]);
    git_ok(session, &["branch", "usagi-tmp/refactor-other/topic"]);
    git_ok(session, &["tag", "usagi-tmp/refactor/checked-out"]);

    fixture.assert_recovered();
    let refs = SystemGit
        .run(repo, &["for-each-ref", "--format=%(refname)"])
        .unwrap()
        .stdout;
    assert!(!refs.contains("refs/heads/usagi-tmp/refactor/"));
    for retained in [
        "refs/heads/feature/keep",
        "refs/heads/usagi-tmp/refactor-other/topic",
        "refs/tags/usagi-tmp/refactor/checked-out",
    ] {
        assert!(refs.lines().any(|line| line == retained), "{refs}");
    }
}

#[test]
fn pushing_a_session_branch_does_not_authorize_ordinary_teardown() {
    let mut fixture = Fixture::new();
    let repo = &fixture.teardown.repository_root;
    let session = &fixture.teardown.session_root;
    git_ok(session, &["commit", "--allow-empty", "-m", "new work"]);
    fixture.push_with_upstream();
    // A short ref would resolve to this already-merged tag.
    git_ok(repo, &["tag", "usagi/refactor", "HEAD"]);
    let inventory = observe_workspace(&SystemGit, repo).unwrap();
    let observed = inventory[0]
        .branches
        .iter()
        .find(|branch| branch.name == "usagi/refactor")
        .unwrap();
    assert!(!observed.merged);
    let effect = WorktreeTeardown::new(SystemGit, SystemSessionWorktreeIo::unreported());
    let error = effect.tear_down(&fixture.teardown).unwrap_err();
    assert!(error.contains("not fully merged into HEAD"), "{error}");
    assert!(fixture.branch_exists());
    assert_eq!(fixture.paths(), fixture.retained);

    // Worktree force and a PR head that predates the push still do not
    // authorize discarding the branch.
    fixture.teardown.force = true;
    fixture.teardown.merged_head_oid = Some(git_ok(repo, &["rev-parse", "HEAD"]));
    assert!(effect.tear_down(&fixture.teardown).is_err());
    assert!(fixture.branch_exists());
    git_ok(repo, &["merge", "--ff-only", "refs/heads/usagi/refactor"]);
    fixture.assert_recovered();
    git_ok(repo, &["show-ref", "--verify", "refs/tags/usagi/refactor"]);
    git_ok(
        repo,
        &["show-ref", "--verify", "refs/remotes/origin/usagi/refactor"],
    );
}

#[test]
fn an_unborn_workspace_head_cannot_be_replaced_by_a_tag() {
    let fixture = Fixture::new();
    let repo = &fixture.teardown.repository_root;
    let session = &fixture.teardown.session_root;
    git_ok(session, &["commit", "--allow-empty", "-m", "unmerged work"]);
    fixture.push_with_upstream();
    git_ok(
        repo,
        &["update-ref", "refs/tags/HEAD", "refs/heads/usagi/refactor"],
    );
    git_ok(repo, &["symbolic-ref", "HEAD", "refs/heads/unborn"]);

    // Git revision lookup can resolve HEAD to the tag without any warning.
    let inventory = observe_workspace(&SystemGit, repo).unwrap_err();
    assert!(inventory.to_string().contains("verify HEAD"), "{inventory}");
    let effect = WorktreeTeardown::new(SystemGit, SystemSessionWorktreeIo::unreported());
    let error = effect.tear_down(&fixture.teardown).unwrap_err();
    assert!(error.contains("could not verify"), "{error}");
    assert!(fixture.branch_exists());
}

#[test]
fn a_tag_named_like_the_full_branch_ref_does_not_block_a_retry() {
    let mut fixture = Fixture::new();
    let repo = &fixture.teardown.repository_root;
    let session = &fixture.teardown.session_root;
    git_ok(session, &["commit", "--allow-empty", "-m", "unmerged work"]);
    git_ok(session, &["tag", "refs/heads/usagi/refactor", "HEAD"]);
    fixture.teardown.force = true;
    fixture.teardown.force_delete_branch = true;
    fixture.assert_recovered();

    fixture.teardown.force = false;
    fixture.teardown.force_delete_branch = false;
    fixture.assert_recovered();
    git_ok(
        repo,
        &[
            "show-ref",
            "--verify",
            "refs/tags/refs/heads/usagi/refactor",
        ],
    );
}

#[test]
fn exact_merged_pr_head_still_authorizes_squash_cleanup() {
    let mut fixture = Fixture::new();
    let repo = &fixture.teardown.repository_root;
    let session = &fixture.teardown.session_root;
    fs::write(session.join("feature"), "work").unwrap();
    git_ok(session, &["add", "feature"]);
    git_ok(session, &["commit", "-m", "new work"]);
    fixture.teardown.merged_head_oid = Some(git_ok(session, &["rev-parse", "HEAD"]));
    git_ok(repo, &["merge", "--squash", "refs/heads/usagi/refactor"]);
    git_ok(repo, &["commit", "-m", "squash merge"]);
    fixture.assert_recovered();
}

#[test]
fn temporary_branch_retry_protects_unmerged_work_and_other_checkouts() {
    let mut fixture = Fixture::new();
    let branch = "usagi-tmp/refactor/wip";
    let repo = &fixture.teardown.repository_root;
    let session = &fixture.teardown.session_root;
    git_ok(session, &["switch", "-c", branch]);
    git_ok(session, &["commit", "--allow-empty", "-m", "wip"]);
    fixture.push_with_upstream();
    fixture.teardown.merged_head_oid = Some(git_ok(session, &["rev-parse", "HEAD"]));

    let effect = WorktreeTeardown::new(SystemGit, SystemSessionWorktreeIo::unreported());
    assert!(
        effect
            .tear_down(&fixture.teardown)
            .unwrap_err()
            .contains("not fully merged")
    );
    git_ok(repo, &["rev-parse", "--verify", branch]);
    let sibling = fixture.teardown.session_container.join("refactor-other");
    git_ok(&sibling, &["switch", branch]);
    fixture.teardown.force = true;
    fixture.teardown.force_delete_branch = true;
    assert!(effect.tear_down(&fixture.teardown).is_err());
    git_ok(repo, &["rev-parse", "--verify", branch]);
    git_ok(&sibling, &["switch", "usagi/refactor-other"]);
    fixture.assert_recovered();
    assert!(
        !SystemGit
            .run(
                repo,
                &["show-ref", "--verify", &format!("refs/heads/{branch}")]
            )
            .unwrap()
            .success
    );
}
