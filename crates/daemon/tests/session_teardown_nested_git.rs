//! What an Agent leaves inside a session tree must not decide whether the
//! session can be removed.
//!
//! The default fixture is a multi-repository workspace: the root is a plain
//! directory, the repository sits one level down, and the session root is a
//! mirror that holds the managed worktree next to directories Git does not own.
//! The single-repository fixture makes the workspace root the repository, so
//! the session root is itself the managed worktree.

use std::fs;
use std::path::{Path, PathBuf};

use usagi_core::domain::id::{OperationId, SessionId};
use usagi_core::domain::session_lifecycle::SessionBranchScope;
use usagi_core::infrastructure::git::{GitRunner, list_worktrees};
use usagi_daemon::infrastructure::session_worktree::{SystemGit, SystemSessionWorktreeIo};
use usagi_daemon::usecase::session_runtime::{SessionWorktreeIo, WorktreeTeardown};
use usagi_daemon::usecase::session_teardown::{PendingTeardown, TeardownEffect};

struct Fixture {
    _temp: tempfile::TempDir,
    repository: PathBuf,
    session: PathBuf,
    /// The worktree usagi registered in `repository` for this session.
    managed: PathBuf,
    teardown: PendingTeardown,
}

impl Fixture {
    fn new() -> Self {
        Self::build(Path::new("app"))
    }

    fn single_repository() -> Self {
        Self::build(Path::new(""))
    }

    /// `relative` places the repository below the workspace root; empty makes
    /// the workspace root the repository.
    fn build(relative: &Path) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(temp.path()).unwrap();
        fs::create_dir(root.join("data")).unwrap();
        let workspace = root.join("workspace");
        let repository = workspace.join(relative);
        fs::create_dir_all(&repository).unwrap();
        init_repository(&repository);
        let container = workspace.join(".usagi/sessions");
        let session = container.join("lp");
        SystemSessionWorktreeIo::unreported()
            .build_session_tree(&SystemGit, &workspace, &session, "usagi/lp", None)
            .unwrap();
        // Joining an empty path would leave a trailing separator in the name.
        let managed = session
            .components()
            .chain(relative.components())
            .collect::<PathBuf>();
        assert!(managed.join(".git").is_file());
        Self {
            _temp: temp,
            repository,
            managed,
            teardown: PendingTeardown {
                session_id: SessionId::new(),
                operation_id: OperationId::new(),
                name: "lp".into(),
                repository_root: workspace,
                data_home: root.join("data"),
                session_container: container,
                session_root: session.clone(),
                force: false,
                delete_branch: true,
                branch_scope: SessionBranchScope::IncludeTemporary,
                branch_name: None,
                force_delete_branch: false,
                merged_head_oid: None,
            },
            session,
        }
    }

    fn tear_down(&self, force: bool) -> Result<(), String> {
        let teardown = PendingTeardown {
            force,
            ..self.teardown.clone()
        };
        WorktreeTeardown::new(SystemGit, SystemSessionWorktreeIo::unreported()).tear_down(&teardown)
    }

    /// The session is gone and the owning repository kept nothing of it.
    fn assert_removed(&self) {
        assert!(!self.session.exists());
        let registered: Vec<PathBuf> = list_worktrees(&SystemGit, &self.repository)
            .unwrap()
            .into_iter()
            .map(|worktree| worktree.path)
            .collect();
        assert_eq!(registered, std::slice::from_ref(&self.repository));
        assert!(
            !SystemGit
                .run(
                    &self.repository,
                    &["rev-parse", "--verify", "refs/heads/usagi/lp"],
                )
                .unwrap()
                .success
        );
    }

    /// A clone an Agent made inside the session, with one linked worktree of
    /// its own next to it. Returns that worktree.
    fn nested_clone_with_worktree(&self, lock: bool) -> PathBuf {
        let clone = self.session.join("scratch/clone");
        fs::create_dir_all(&clone).unwrap();
        init_repository(&clone);
        let worktree = self.session.join("scratch/clone-worktree");
        let mut args = vec!["worktree", "add", "-q"];
        if lock {
            args.push("--lock");
        }
        args.extend(["-b", "side", worktree.to_str().unwrap()]);
        git_ok(&clone, &args);
        worktree
    }
}

fn init_repository(repository: &Path) {
    for args in [
        vec!["init", "-q", "-b", "main"],
        vec!["config", "user.name", "Nested"],
        vec!["config", "user.email", "nested@example.com"],
        // A developer's global signing setup must not decide whether the
        // fixture commit can be made.
        vec!["config", "commit.gpgsign", "false"],
        vec!["commit", "-q", "--allow-empty", "-m", "root"],
    ] {
        git_ok(repository, &args);
    }
}

fn git_ok(repository: &Path, args: &[&str]) {
    let output = SystemGit.run(repository, args).unwrap();
    assert!(output.success, "git {args:?}: {}", output.stderr);
}

/// The marker a package manager drops into its cache: a `.git` that is an empty
/// regular file. Git refuses to work anywhere below it.
fn write_empty_git_marker(cache: &Path) {
    fs::create_dir_all(cache.join("package")).unwrap();
    fs::write(cache.join(".git"), b"").unwrap();
    fs::write(cache.join("package/source.py"), b"cached").unwrap();
    for directory in [cache.to_path_buf(), cache.join("package")] {
        let status = SystemGit.run(&directory, &["status"]).unwrap();
        assert!(!status.success);
        assert!(
            status.stderr.contains("invalid gitfile format"),
            "{}",
            status.stderr
        );
    }
}

#[test]
fn an_empty_git_file_left_in_the_session_tree_does_not_stop_the_removal() {
    for force in [false, true] {
        let fixture = Fixture::new();
        write_empty_git_marker(&fixture.session.join("scratch/uv-cache/sdists-v9"));
        if force {
            // Archiving refuses this shape, which only a forced removal may
            // discard, so the unforced half keeps its artifacts archivable.
            write_empty_git_marker(&fixture.session.join("artifacts/.qa/uv-cache/sdists-v9"));
        }
        fixture.tear_down(force).unwrap();
        fixture.assert_removed();
        // A drain that runs again over the removed tree stays a success.
        fixture.tear_down(force).unwrap();
    }
}

#[test]
fn a_forced_removal_completes_over_a_worktree_git_refuses_to_remove() {
    let fixture = Fixture::new();
    let locked = fixture.nested_clone_with_worktree(true);
    fs::write(locked.join("draft.txt"), b"unsaved").unwrap();

    // Not forced, the refusal is the answer: nothing has been deleted.
    let refusal = fixture.tear_down(false).unwrap_err();
    assert!(refusal.contains("git worktree remove failed"), "{refusal}");
    assert!(locked.join("draft.txt").is_file());
    assert!(fixture.session.join("app/.git").is_file());

    fixture.tear_down(true).unwrap();
    fixture.assert_removed();
}

#[test]
fn unforced_teardown_preserves_untracked_files_hidden_by_git_status() {
    for fixture in [Fixture::single_repository(), Fixture::new()] {
        git_ok(
            &fixture.repository,
            &["config", "--local", "status.showUntrackedFiles", "no"],
        );
        let note = fixture.managed.join("note.txt");
        fs::write(&note, b"local draft").unwrap();

        // The user's Git still hides the file. Both usagi and Git's internal
        // check during removal must see it.
        let raw = std::process::Command::new("git")
            .current_dir(&fixture.managed)
            .args(["status", "--porcelain"])
            .output()
            .unwrap();
        assert!(raw.status.success());
        assert_eq!(raw.stdout, b"");
        let status = SystemGit
            .run(&fixture.managed, &["status", "--porcelain"])
            .unwrap();
        assert!(status.success);
        assert_eq!(status.stdout, "?? note.txt\n");

        let refusal = fixture.tear_down(false).unwrap_err();
        assert!(refusal.contains("modified or untracked"), "{refusal}");
        assert_eq!(fs::read(note).unwrap(), b"local draft");
        fixture.tear_down(true).unwrap();
        fixture.assert_removed();
    }
}

#[test]
fn an_unforced_removal_still_refuses_unsaved_work_in_a_nested_worktree() {
    let fixture = Fixture::new();
    let worktree = fixture.nested_clone_with_worktree(false);
    write_empty_git_marker(&fixture.session.join("scratch/uv-cache/sdists-v9"));
    fs::write(worktree.join("draft.txt"), b"unsaved").unwrap();

    let refusal = fixture.tear_down(false).unwrap_err();
    assert!(refusal.contains("modified or untracked"), "{refusal}");
    assert_eq!(fs::read(worktree.join("draft.txt")).unwrap(), b"unsaved");
    assert!(fixture.session.join("app/.git").is_file());

    fixture.tear_down(true).unwrap();
    fixture.assert_removed();
}

/// Whether the owning repository still holds the managed worktree locked.
fn managed_worktree_is_locked(fixture: &Fixture) -> bool {
    let listing = SystemGit
        .run(&fixture.repository, &["worktree", "list", "--porcelain"])
        .unwrap();
    assert!(listing.success, "{}", listing.stderr);
    let managed = format!("worktree {}", fixture.managed.display());
    listing.stdout.split("\n\n").any(|entry| {
        entry.lines().next() == Some(managed.as_str())
            && entry.lines().any(|line| line.starts_with("locked"))
    })
}

// The two layouts own the managed worktree through a different teardown path:
// the session root itself, or one repository of a mirrored workspace. Each
// layout is its own test so a failure in one does not hide the other.

fn forced_removal_completes_over_a_locked_managed_worktree(fixture: &Fixture) {
    let managed = fixture.managed.to_str().unwrap();
    git_ok(&fixture.repository, &["worktree", "lock", "--", managed]);
    fs::write(fixture.managed.join("draft.txt"), b"unsaved").unwrap();

    // Not forced, the lock is the answer and nothing is unlocked or deleted.
    let refusal = fixture.tear_down(false).unwrap_err();
    assert!(refusal.contains("locked working tree"), "{refusal}");
    assert_eq!(
        fs::read(fixture.managed.join("draft.txt")).unwrap(),
        b"unsaved"
    );
    assert!(managed_worktree_is_locked(fixture));

    fixture.tear_down(true).unwrap();
    fixture.assert_removed();
    // A drain that runs again over the removed session stays a success.
    fixture.tear_down(true).unwrap();
    fixture.assert_removed();
}

fn forced_removal_reclaims_a_locked_registration_whose_tree_is_gone(fixture: &Fixture) {
    let managed = fixture.managed.to_str().unwrap();
    git_ok(&fixture.repository, &["worktree", "lock", "--", managed]);
    fs::remove_dir_all(&fixture.session).unwrap();

    let refusal = fixture.tear_down(false).unwrap_err();
    assert!(refusal.contains("locked working tree"), "{refusal}");
    assert!(managed_worktree_is_locked(fixture));

    fixture.tear_down(true).unwrap();
    fixture.assert_removed();
}

#[test]
fn a_forced_removal_completes_over_a_locked_managed_worktree_of_a_mirrored_workspace() {
    forced_removal_completes_over_a_locked_managed_worktree(&Fixture::new());
}

#[test]
fn a_forced_removal_completes_over_a_locked_managed_worktree_of_a_single_repository() {
    forced_removal_completes_over_a_locked_managed_worktree(&Fixture::single_repository());
}

#[test]
fn a_forced_removal_reclaims_a_locked_registration_whose_tree_is_gone_in_a_mirrored_workspace() {
    forced_removal_reclaims_a_locked_registration_whose_tree_is_gone(&Fixture::new());
}

#[test]
fn a_forced_removal_reclaims_a_locked_registration_whose_tree_is_gone_in_a_single_repository() {
    forced_removal_reclaims_a_locked_registration_whose_tree_is_gone(&Fixture::single_repository());
}

/// A nested directory whose `.git` is not a repository makes Git answer for
/// whichever repository encloses the workspace. That repository is not part of
/// the workspace, so tearing a session down must leave its branches alone —
/// including one that happens to carry the session's name.
#[test]
fn a_broken_nested_git_directory_does_not_reach_the_enclosing_repository() {
    let fixture = Fixture::new();
    let workspace = &fixture.teardown.repository_root;
    let enclosing = workspace.parent().unwrap();
    init_repository(enclosing);
    for branch in ["usagi/lp", "usagi-tmp/lp/scratch"] {
        git_ok(enclosing, &["branch", branch]);
    }
    let broken = workspace.join("broken");
    fs::create_dir_all(broken.join(".git")).unwrap();
    // The premise: Git, run in the broken directory, answers for the enclosing
    // repository rather than failing.
    let top = SystemGit
        .run(&broken, &["rev-parse", "--show-toplevel"])
        .unwrap();
    assert_eq!(Path::new(top.stdout.trim()), enclosing, "{}", top.stderr);

    for force in [false, true] {
        fixture.tear_down(force).unwrap();
        fixture.assert_removed();
        let branches = SystemGit
            .run(
                enclosing,
                &["for-each-ref", "--format=%(refname:short)", "refs/heads/"],
            )
            .unwrap();
        assert_eq!(
            branches.stdout.lines().collect::<Vec<_>>(),
            ["main", "usagi-tmp/lp/scratch", "usagi/lp"]
        );
    }
}

/// The same holds for the marker a tool drops to stop Git from looking further
/// up: an empty `.git` file makes every Git command below it fail, which must
/// not fail the teardown of a session that never had anything there.
#[test]
fn an_empty_git_file_in_the_workspace_does_not_stop_a_teardown() {
    let fixture = Fixture::new();
    write_empty_git_marker(&fixture.teardown.repository_root.join("cache"));
    fixture.tear_down(false).unwrap();
    fixture.assert_removed();
}

/// Builds the session `next` beside the fixture's own and returns what the
/// build reported.
fn build_next(fixture: &Fixture) -> (anyhow::Result<()>, Vec<String>, PathBuf) {
    let reports = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let io = SystemSessionWorktreeIo::new(std::sync::Arc::new({
        let reports = std::sync::Arc::clone(&reports);
        move |message: &str| reports.lock().unwrap().push(message.to_owned())
    }));
    let session = fixture.teardown.session_container.join("next");
    let result = io.build_session_tree(
        &SystemGit,
        &fixture.teardown.repository_root,
        &session,
        "usagi/next",
        None,
    );
    let reports = reports.lock().unwrap().clone();
    (result, reports, session)
}

fn branch_exists(repository: &Path, branch: &str) -> bool {
    SystemGit
        .run(
            repository,
            &["rev-parse", "--verify", &format!("refs/heads/{branch}")],
        )
        .unwrap()
        .success
}

/// Creating a session must not check the enclosing repository out either: a
/// teardown would then have nothing it is allowed to reclaim there. A `.git`
/// with something in it was meant to be a repository, so the create stops and
/// says what to repair instead of silently building a session without it.
#[test]
fn a_damaged_nested_repository_stops_the_session_from_being_built() {
    let fixture = Fixture::new();
    let workspace = &fixture.teardown.repository_root;
    let enclosing = workspace.parent().unwrap();
    init_repository(enclosing);
    fs::create_dir_all(workspace.join("broken/.git")).unwrap();
    fs::write(workspace.join("broken/.git/HEAD"), "ref: refs/heads/main\n").unwrap();

    let (result, reports, session) = build_next(&fixture);
    let error = result.unwrap_err().to_string();
    assert!(
        error.contains("is unusable: Git does not accept its .git entry as a repository")
            && error.contains("repair it, or remove")
            && error.contains("broken/.git"),
        "{error}"
    );
    assert_eq!(reports, [] as [String; 0]);
    // The half-built tree is compensated in the repository that is usable, and
    // the enclosing repository was never touched.
    assert!(!session.exists());
    for repository in [enclosing, fixture.repository.as_path()] {
        assert!(
            !branch_exists(repository, "usagi/next"),
            "{}",
            repository.display()
        );
    }
    let registered = list_worktrees(&SystemGit, enclosing).unwrap();
    assert_eq!(registered.len(), 1);
}

/// An empty `.git` file or directory is a marker, not a repository: a cache or
/// a vendored tree carries one. It must not make every session create fail.
/// The directory is left out of the session and the create says so; the
/// enclosing repository Git would have answered for is never checked out.
#[test]
fn an_empty_git_marker_is_left_out_of_the_session_instead_of_failing_the_create() {
    let fixture = Fixture::new();
    let workspace = &fixture.teardown.repository_root;
    let enclosing = workspace.parent().unwrap();
    init_repository(enclosing);
    write_empty_git_marker(&workspace.join("cache"));
    fs::create_dir_all(workspace.join("vendor/.git")).unwrap();
    fs::write(workspace.join("vendor/file"), "content").unwrap();

    let (result, reports, session) = build_next(&fixture);
    result.unwrap();
    assert_eq!(reports.len(), 2, "{reports:?}");
    for (report, directory) in reports.iter().zip(["cache", "vendor"]) {
        assert!(
            report.starts_with(&format!(
                "session create leaves out the nested directory {}: Git does not accept",
                workspace.join(directory).display()
            )),
            "{report}"
        );
    }
    assert!(session.join("app/.git").is_file());
    assert!(!session.join("cache").exists() && !session.join("vendor").exists());
    assert!(branch_exists(&fixture.repository, "usagi/next"));
    assert!(!branch_exists(enclosing, "usagi/next"));
    assert_eq!(list_worktrees(&SystemGit, enclosing).unwrap().len(), 1);

    // The session built around the markers is torn down around them too.
    let teardown = PendingTeardown {
        name: "next".into(),
        session_root: session.clone(),
        ..fixture.teardown.clone()
    };
    WorktreeTeardown::new(SystemGit, SystemSessionWorktreeIo::unreported())
        .tear_down(&teardown)
        .unwrap();
    assert!(!session.exists());
    assert!(!branch_exists(&fixture.repository, "usagi/next"));
}

/// A bare repository behind a `.git` entry has no work tree of its own, but it
/// is a repository: sessions check it out and tear it down like any other.
#[test]
fn a_nested_bare_repository_is_still_a_repository_of_the_workspace() {
    let fixture = Fixture::new();
    let workspace = &fixture.teardown.repository_root;
    let bare = workspace.join("bare");
    fs::create_dir(&bare).unwrap();
    git_ok(
        workspace,
        &[
            "clone",
            "-q",
            "--bare",
            fixture.repository.to_str().unwrap(),
            bare.join(".git").to_str().unwrap(),
        ],
    );

    let (result, reports, session) = build_next(&fixture);
    result.unwrap();
    assert_eq!(reports, [] as [String; 0]);
    assert!(session.join("bare/.git").is_file());
    assert!(branch_exists(&bare, "usagi/next"));

    let teardown = PendingTeardown {
        name: "next".into(),
        session_root: session.clone(),
        ..fixture.teardown.clone()
    };
    WorktreeTeardown::new(SystemGit, SystemSessionWorktreeIo::unreported())
        .tear_down(&teardown)
        .unwrap();
    assert!(!session.exists());
    assert!(!branch_exists(&bare, "usagi/next"));
}
