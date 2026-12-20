//! Real Git and filesystem adapters for daemon-owned session worktrees.

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use usagi_core::infrastructure::bounded_process::{
    ChildCommandOutput, ChildOutputError, ChildPolicy, execute_command_output,
    execute_command_output_until,
};
use usagi_core::infrastructure::git::{
    GitOutput, GitRunner, add_worktree, confined_git_command, delete_branch, is_linked_worktree,
    is_repo_root, is_stray_git_marker, is_unmirrored_entry, nested_repository_refusal,
    remove_worktree, workspace_repositories_with_check,
};

use crate::usecase::session_runtime::SessionWorktreeIo;

/// Executes Git commands for the daemon composition root.
pub struct SystemGit;

impl GitRunner for SystemGit {
    /// Every session Git effect — create, the nested worktrees of a mirrored
    /// tree, remove — reaches the binary here, so confining the environment once
    /// at this seam scopes all of them. The daemon inherits the environment of
    /// whoever started it, and an inherited `GIT_DIR` (or any of the rest of the
    /// namespace) outranks the `-C <repo>` this passes.
    #[coverage(off)] // coverage: reason=real_io owner=daemon expires=2027-01-31 tests=session_runtime_fake_git_contract,git_environment_confinement
    fn run(&self, repo: &Path, args: &[&str]) -> anyhow::Result<GitOutput> {
        execute_git_command(
            git_command(repo, args),
            git_timeout(args),
            &AtomicBool::new(false),
        )
    }
}

/// A teardown may spend minutes inside Git itself. Keep its normal unbounded
/// removal budget, but reap the process group when the daemon shuts down.
pub struct TeardownGit(pub Arc<AtomicBool>);

impl GitRunner for TeardownGit {
    fn run(&self, repo: &Path, args: &[&str]) -> anyhow::Result<GitOutput> {
        check_shutdown(&|| self.0.load(Ordering::Acquire))?;
        execute_git_command(git_command(repo, args), git_timeout(args), &self.0)
    }
}

fn git_command(repo: &Path, args: &[&str]) -> Command {
    let mut command = confined_git_command(repo);
    command.args(args);
    if args.starts_with(&["--no-replace-objects"]) {
        // The immutable graph also excludes local grafts and shallow boundaries. This
        // trusted setting must follow confinement, which strips inherited GIT_*.
        command.env("GIT_GRAFT_FILE", "/dev/null");
        command.env("GIT_SHALLOW_FILE", "/dev/null");
    }
    command
}

fn git_timeout(args: &[&str]) -> Option<Duration> {
    let args = args.strip_prefix(&["--no-replace-objects"]).unwrap_or(args);
    // Teardown runs outside the session lock in a daemon-owned worker. A large
    // target/ tree legitimately takes minutes, so removal must await completion.
    if args.starts_with(&["worktree", "remove"]) {
        return None;
    }
    let observation = args.first().is_some_and(|argument| {
        matches!(
            *argument,
            "status"
                | "rev-parse"
                | "merge-base"
                | "symbolic-ref"
                | "rev-list"
                | "for-each-ref"
                | "show-ref"
        )
    }) || args.starts_with(&["worktree", "list"]);
    Some(Duration::from_secs(if observation { 2 } else { 30 }))
}

fn execute_git_command(
    command: Command,
    timeout: Option<Duration>,
    abort: &AtomicBool,
) -> anyhow::Result<GitOutput> {
    bounded_git_output(execute_command_output_until(
        command,
        timeout,
        Duration::from_millis(100),
        8 * 1024 * 1024,
        abort,
    ))
}

fn bounded_git_output(
    result: Result<ChildCommandOutput, ChildOutputError>,
) -> anyhow::Result<GitOutput> {
    let output = result?;
    Ok(GitOutput {
        success: output.success,
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    })
}

/// Where [`SystemSessionWorktreeIo`] reports what a session effect did that its
/// result does not show: what a forced removal overrode, and which nested
/// directory an effect left alone because Git does not accept it as a
/// repository.
///
/// The composition root wires the persistent error log. Nothing in this crate
/// does, so a test that drives the real filesystem boundary cannot append to the
/// log of whoever runs it.
pub type SessionEffectReport = Arc<dyn Fn(&str) + Send + Sync>;

/// Filesystem boundary used by the daemon composition root.
pub struct SystemSessionWorktreeIo {
    report: SessionEffectReport,
    shutdown: Arc<AtomicBool>,
}

impl SystemSessionWorktreeIo {
    /// Reports every overridden refusal and skipped directory to `report`.
    #[must_use]
    pub fn new(report: SessionEffectReport) -> Self {
        Self {
            report,
            shutdown: Arc::default(),
        }
    }

    /// Stop long filesystem walks promptly when the worker is being joined.
    #[must_use]
    pub fn with_shutdown(mut self, shutdown: Arc<AtomicBool>) -> Self {
        self.shutdown = shutdown;
        self
    }

    fn cancelled(&self) -> bool {
        self.shutdown.load(Ordering::Acquire)
    }

    /// Drops the reports. Only for callers that cannot reach a session effect
    /// (repository enumeration) and for tests and fixtures that need just the
    /// filesystem effects. A boundary that may build or remove a session tree
    /// must be built with [`Self::new`], or what it overrides or skips leaves
    /// no record.
    #[must_use]
    pub fn unreported() -> Self {
        Self::new(Arc::new(drop_report))
    }
}

fn drop_report(_message: &str) {}

impl SessionWorktreeIo for SystemSessionWorktreeIo {
    #[coverage(off)] // coverage: reason=real_io owner=daemon expires=2027-01-31 tests=session_runtime_fake_fs_contract
    fn remove_file_best_effort(&self, path: &Path) {
        let _ = std::fs::remove_file(path);
    }

    #[coverage(off)] // coverage: reason=real_io owner=daemon expires=2027-01-31 tests=session_runtime_fake_fs_contract
    fn path_occupied(&self, path: &Path) -> bool {
        std::fs::symlink_metadata(path).is_ok()
    }

    #[coverage(off)] // coverage: reason=real_io owner=daemon expires=2027-01-31 tests=session_runtime_fake_fs_contract
    fn canonical_path(&self, path: &Path) -> Option<PathBuf> {
        std::fs::canonicalize(path).ok()
    }

    #[coverage(off)] // coverage: reason=real_io owner=daemon expires=2027-01-31 tests=session_runtime_fake_fs_contract
    fn is_repo_root(&self, path: &Path) -> bool {
        is_repo_root(path)
    }

    #[coverage(off)] // coverage: reason=real_io owner=daemon expires=2027-01-31 tests=session_runtime_fake_fs_contract
    fn is_linked_worktree(&self, path: &Path) -> bool {
        is_linked_worktree(path)
    }

    #[coverage(off)] // coverage: reason=real_io owner=daemon expires=2027-01-31 tests=orphan_session_entries_are_sorted_and_direct
    fn session_entries(&self, container: &Path) -> anyhow::Result<Vec<String>> {
        let mut names = match std::fs::read_dir(container) {
            Ok(entries) => entries
                .filter_map(Result::ok)
                .filter_map(|entry| entry.file_name().into_string().ok())
                .collect::<Vec<_>>(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(error) => return Err(error.into()),
        };
        names.sort();
        Ok(names)
    }

    fn workspace_repositories(&self, workspace_root: &Path) -> anyhow::Result<Vec<PathBuf>> {
        // Shared with `usagi clean`, which has to find a branch in every
        // repository a teardown may have left it in.
        Ok(workspace_repositories_with_check(workspace_root, &|| {
            check_shutdown(&|| self.cancelled())
        })?)
    }

    #[coverage(off)] // coverage: reason=real_io owner=daemon expires=2027-01-31 tests=session_runtime_fake_fs_contract
    fn build_session_tree(
        &self,
        git: &dyn GitRunner,
        workspace_root: &Path,
        destination: &Path,
        branch: &str,
        base_ref: Option<&str>,
    ) -> anyhow::Result<()> {
        let mut created = Vec::new();
        let result = if self.is_repo_root(workspace_root) {
            if let Some(parent) = destination.parent() {
                std::fs::create_dir_all(parent)?;
            }
            add_worktree(git, workspace_root, destination, branch, base_ref)?;
            created.push((workspace_root.to_path_buf(), destination.to_path_buf()));
            Ok(())
        } else {
            std::fs::create_dir_all(destination)?;
            mirror_directory(
                self,
                git,
                workspace_root,
                destination,
                branch,
                base_ref,
                &mut created,
            )
        }
        .and_then(|()| {
            usagi_core::infrastructure::artifacts::prepare_session(destination).map_err(Into::into)
        });
        if let Err(error) = result {
            let mut cleanup = Vec::new();
            for (repository, worktree) in created.into_iter().rev() {
                if let Err(error) = remove_worktree(git, &repository, &worktree, true) {
                    cleanup.push(error.to_string());
                }
                if let Err(error) = delete_branch(git, &repository, branch, true) {
                    cleanup.push(error.to_string());
                }
            }
            if let Err(remove_error) = remove_tree(destination, &|| false)
                && remove_error.kind() != std::io::ErrorKind::NotFound
            {
                cleanup.push(remove_error.to_string());
            }
            if cleanup.is_empty() {
                return Err(error);
            }
            return Err(anyhow::anyhow!(
                "{error}; compensation failed: {}",
                cleanup.join("; ")
            ));
        }
        Ok(())
    }

    fn run_setup_command(&self, session_root: &Path, command: &str) -> anyhow::Result<()> {
        let mut child = Command::new("/bin/sh");
        child.args(["-lc", command]).current_dir(session_root);
        let output = execute_command_output(
            child,
            ChildPolicy {
                timeout: Duration::from_secs(300),
                terminate_grace: Duration::from_millis(100),
                output_limit: 8 * 1024 * 1024,
            },
        )?;
        if output.success {
            Ok(())
        } else {
            Err(anyhow::anyhow!("setup command exited with non-zero status"))
        }
    }

    #[coverage(off)] // coverage: reason=real_io owner=daemon expires=2027-01-31 tests=session_runtime_fake_fs_contract
    fn remove_session_tree(
        &self,
        git: &dyn GitRunner,
        session_root: &Path,
        force: bool,
    ) -> anyhow::Result<()> {
        let cancelled = || self.cancelled();
        check_shutdown(&cancelled)?;
        usagi_core::infrastructure::artifacts::archive_before_removal(
            session_root,
            force,
            &*self.report,
        )?;
        let mut worktrees = Vec::new();
        if collect_session_worktrees(self, session_root, &mut worktrees).is_err() {
            check_shutdown(&cancelled)?;
            let _ = grant_owner_access(session_root, &cancelled);
            worktrees.clear();
            collect_session_worktrees(self, session_root, &mut worktrees)?;
        }
        worktrees.sort_by_key(|path| std::cmp::Reverse(path.components().count()));
        remove_linked_worktrees(git, &worktrees, force, &*self.report, &cancelled)?;
        match remove_tree(session_root, &cancelled) {
            Ok(()) => Ok(()),
            Err(error)
                if error.kind() == std::io::ErrorKind::NotFound
                    && !session_root.try_exists()? =>
            {
                Ok(())
            }
            Err(error) => Err(error.into()),
        }
    }

    fn report_effect(&self, message: &str) {
        (self.report)(message);
    }
}

/// Ask Git to remove each linked worktree found inside a session tree.
///
/// Without `force` this is the safety gate: Git refuses a worktree with
/// modified or untracked files, and any refusal — including one that only says
/// Git could not judge the worktree — stops the teardown before a file is
/// deleted.
///
/// With `force` the caller has already chosen to discard the tree, so nothing an
/// Agent left inside it may keep the session alive: a locked worktree, a gitfile
/// that changed after the scan, a Git that cannot start. The refusal is reported
/// and the walk continues, because the directory removal that follows deletes
/// the files either way. That leaves no registration behind for a repository
/// inside the tree, which is deleted with it, and the managed worktrees are
/// removed once more through their owning repository after the tree is gone,
/// where the teardown overrides a lock that Git still honours.
fn remove_linked_worktrees(
    git: &dyn GitRunner,
    worktrees: &[PathBuf],
    force: bool,
    report: &dyn Fn(&str),
    cancelled: &dyn Fn() -> bool,
) -> anyhow::Result<()> {
    for worktree in worktrees {
        check_shutdown(cancelled)?;
        if let Err(error) = remove_worktree(git, worktree, worktree, force) {
            // A forced delete overrides a refusal, never a shutdown.
            check_shutdown(cancelled)?;
            if !force {
                return Err(error);
            }
            report(&format!(
                "forced session removal deletes {} without git: {error}",
                worktree.display()
            ));
        }
    }
    Ok(())
}

#[coverage(off)] // coverage: reason=real_io owner=daemon expires=2027-01-31 tests=session_runtime_fake_fs_contract
fn mirror_directory(
    io: &SystemSessionWorktreeIo,
    git: &dyn GitRunner,
    source: &Path,
    destination: &Path,
    branch: &str,
    base_ref: Option<&str>,
    created: &mut Vec<(PathBuf, PathBuf)>,
) -> anyhow::Result<()> {
    let mut entries = std::fs::read_dir(source)?.collect::<std::io::Result<Vec<_>>>()?;
    entries.sort_by_key(std::fs::DirEntry::file_name);
    for entry in entries {
        let name = entry.file_name();
        if is_unmirrored_entry(&name) {
            continue;
        }
        let source = entry.path();
        let target = destination.join(&name);
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            if io.is_linked_worktree(&source) {
                continue;
            }
            if io.is_repo_root(&source) {
                // A `.git` entry Git does not accept either fails every command
                // run there or makes Git answer for a repository above the
                // workspace, which the session must not check out. Teardown
                // skips such a directory for the same reason, so nothing is
                // created through it either: an empty marker is left out of
                // the session, and a damaged repository stops the create.
                if let Some(reason) = nested_repository_refusal(git, &source)? {
                    if is_stray_git_marker(&source) {
                        (io.report)(&format!(
                            "session create leaves out the nested directory {}: {reason}",
                            source.display()
                        ));
                        continue;
                    }
                    anyhow::bail!(
                        "nested repository {} is unusable: {reason}; repair it, or remove \
                         {} if the directory is not meant to be a repository",
                        source.display(),
                        source.join(".git").display()
                    );
                }
                add_worktree(git, &source, &target, branch, base_ref)?;
                created.push((source, target));
            } else {
                std::fs::create_dir_all(&target)?;
                mirror_directory(io, git, &source, &target, branch, base_ref, created)?;
            }
        } else if file_type.is_file() {
            std::fs::copy(source, target)?;
        } else if file_type.is_symlink() {
            let link_target = std::fs::read_link(&source)?;
            if is_confined_relative_symlink(&link_target) {
                std::os::unix::fs::symlink(link_target, target)?;
            }
        }
    }
    Ok(())
}

fn is_confined_relative_symlink(target: &Path) -> bool {
    !target.is_absolute()
        && !target
            .components()
            .any(|component| matches!(component, std::path::Component::ParentDir))
}

fn check_shutdown(cancelled: &dyn Fn() -> bool) -> std::io::Result<()> {
    if cancelled() {
        return Err(std::io::ErrorKind::Interrupted.into());
    }
    Ok(())
}

/// Like `remove_dir_all`, keep each parent pinned and never descend through
/// a symlink. Check shutdown between entries, even in a single huge directory.
fn remove_directory(
    parent: std::os::fd::BorrowedFd<'_>,
    name: &Path,
    cancelled: &dyn Fn() -> bool,
) -> std::io::Result<()> {
    use rustix::fs::{AtFlags, Dir, FileType, Mode, OFlags, openat, statat, unlinkat};
    use std::os::unix::ffi::OsStrExt as _;

    check_shutdown(cancelled)?;
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let mut entries = Dir::new(openat(parent, name, flags, Mode::empty())?)?;
    while let Some(entry) = entries.read() {
        let entry = entry?;
        let child = entry.file_name();
        if matches!(child.to_bytes(), b"." | b"..") {
            continue;
        }
        check_shutdown(cancelled)?;
        let dir = entries.fd()?;
        let mode = statat(dir, child, AtFlags::SYMLINK_NOFOLLOW)?.st_mode;
        if FileType::from_raw_mode(mode) == FileType::Directory {
            let child = Path::new(std::ffi::OsStr::from_bytes(child.to_bytes()));
            remove_directory(dir, child, cancelled)?;
        } else {
            unlinkat(dir, child, AtFlags::empty())?;
        }
    }
    unlinkat(parent, name, AtFlags::REMOVEDIR)?;
    Ok(())
}

/// Remove `root` and everything under it.
///
/// A directory without the owner-write bit refuses the unlink of its own
/// children, so `remove_dir_all` alone fails with `PermissionDenied` and the
/// session can never be torn down. A session tree picks such a directory up from
/// whatever ran inside it, which the removal has to cope with rather than
/// diagnose.
///
/// The repair therefore runs on that one error, and the removal is retried only
/// when a mode actually changed: a `PermissionDenied` that no mode in the tree
/// explains — the container above it is unwritable, say — keeps its original
/// error rather than paying for a second traversal. That signal is a lower
/// bound, not a proof. Widening a deep directory while a shallow one refuses the
/// chmod still reports a change, so that attempt spends one more removal; the
/// next one sees the deep directory already open and skips the retry. The walk
/// itself is bounded by the tree being deleted, and widening permissions there
/// costs nothing, since the tree is on its way out.
fn remove_tree(root: &Path, cancelled: &dyn Fn() -> bool) -> std::io::Result<()> {
    match remove_directory(rustix::fs::CWD, root, cancelled) {
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            if grant_owner_access(root, cancelled) {
                remove_directory(rustix::fs::CWD, root, cancelled)
            } else {
                Err(error)
            }
        }
        result => result,
    }
}

/// Give the owner read, write and traverse permission on `root` and on every
/// directory beneath it, reporting whether any mode actually changed.
///
/// The chmod precedes the descent, so a directory that denied its own listing is
/// readable by the time the walk reaches its children.
///
/// Only directories matter, because a read-only *file* is unlinked through its
/// parent, so anything else ends the walk. Reading the metadata without
/// following links is what keeps a symlink out: it is never reported as a
/// directory, so the walk stops at the link rather than reaching through it into
/// a tree that is not being deleted. Every effect is best-effort — the retry in
/// [`remove_tree`] is what reports whether the removal actually became possible.
fn grant_owner_access(root: &Path, cancelled: &dyn Fn() -> bool) -> bool {
    let Ok(metadata) = std::fs::symlink_metadata(root) else {
        return false;
    };
    if !metadata.is_dir() {
        return false;
    }
    let mut granted = false;
    let mode = metadata.permissions().mode();
    if mode & 0o700 != 0o700 {
        let mut permissions = metadata.permissions();
        permissions.set_mode(mode | 0o700);
        granted = std::fs::set_permissions(root, permissions).is_ok();
    }
    // Flattened rather than matched: a directory that cannot be listed
    // contributes nothing, exactly as an empty one does, and giving that case a
    // branch of its own would leave a line no test can reach — the chmod above
    // is what would have to fail for the listing to, and the owner's own chmod
    // does not.
    for entry in std::fs::read_dir(root).into_iter().flatten().flatten() {
        if cancelled() {
            break;
        }
        granted |= grant_owner_access(&entry.path(), cancelled);
    }
    granted
}

#[coverage(off)] // coverage: reason=real_io owner=daemon expires=2027-01-31 tests=session_runtime_fake_fs_contract
fn collect_session_worktrees(
    io: &SystemSessionWorktreeIo,
    directory: &Path,
    worktrees: &mut Vec<PathBuf>,
) -> anyhow::Result<()> {
    check_shutdown(&|| io.cancelled())?;
    if !directory.exists() {
        return Ok(());
    }
    if io.is_linked_worktree(directory) {
        worktrees.push(directory.into());
        return Ok(());
    }
    for entry in std::fs::read_dir(directory)? {
        check_shutdown(&|| io.cancelled())?;
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            collect_session_worktrees(io, &entry.path(), worktrees)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Leaves a narrowed directory usable again when the test ends, so an
    /// assertion that fails partway cannot strand a temporary tree that the
    /// runner is then unable to remove.
    struct UnlockOnDrop(PathBuf);

    impl Drop for UnlockOnDrop {
        fn drop(&mut self) {
            let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o700));
        }
    }

    fn mode(path: &Path) -> u32 {
        std::fs::symlink_metadata(path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777
    }

    #[test]
    fn shutdown_interrupts_a_partly_removed_tree_without_following_links() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("session");
        let target = root.join("target");
        std::fs::create_dir_all(&target).unwrap();
        let outside = tmp.path().join("outside");
        std::fs::create_dir(&outside).unwrap();
        std::fs::write(outside.join("keep"), "kept").unwrap();
        std::os::unix::fs::symlink(&outside, target.join("link")).unwrap();
        for name in ["one", "two", "three"] {
            std::fs::write(target.join(name), "work").unwrap();
        }

        let remaining = || std::fs::read_dir(&target).unwrap().count();
        let error = remove_tree(&root, &|| remaining() < 4).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::Interrupted);
        assert_eq!(remaining(), 3);
        assert!(!grant_owner_access(&root, &|| true));
        remove_tree(&root, &|| false).unwrap();
        assert!(!root.exists());
        assert_eq!(
            std::fs::read_to_string(outside.join("keep")).unwrap(),
            "kept"
        );
    }

    #[test]
    fn teardown_git_uses_the_shutdown_flag_before_and_during_removal() {
        let tmp = tempfile::tempdir().unwrap();
        let shutdown = Arc::new(AtomicBool::new(false));
        let git = TeardownGit(Arc::clone(&shutdown));
        assert!(git.run(tmp.path(), &["--version"]).unwrap().success);

        let ready = tmp.path().join("ready");
        let mut command = Command::new("sh");
        command
            .args(["-c", r#"printf ready > "$1"; exec sleep 10"#, "git"])
            .arg(&ready);
        let flag = Arc::clone(&shutdown);
        let worker = std::thread::spawn(move || execute_git_command(command, None, &flag));
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !ready.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        shutdown.store(true, Ordering::Release);
        let error = worker.join().unwrap().unwrap_err();
        assert!(ready.exists());
        assert_eq!(error.downcast_ref(), Some(&ChildOutputError::TimedOut));
        assert!(git.run(tmp.path(), &["--version"]).is_err());
    }

    #[test]
    fn a_write_denying_directory_no_longer_strands_the_removal() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("session");
        std::fs::create_dir_all(root.join("locked").join("nested")).unwrap();
        std::fs::write(root.join("locked").join("nested").join("deep.txt"), b"x").unwrap();
        std::fs::write(root.join("locked").join("held.txt"), b"x").unwrap();
        // Deepest first: a parent that already denies writes would refuse the
        // chmod of its own children.
        let _unlock = [
            UnlockOnDrop(root.join("locked")),
            UnlockOnDrop(root.join("locked").join("nested")),
        ];
        std::fs::set_permissions(
            root.join("locked").join("nested"),
            std::fs::Permissions::from_mode(0o500),
        )
        .unwrap();
        std::fs::set_permissions(root.join("locked"), std::fs::Permissions::from_mode(0o500))
            .unwrap();

        // This is the behaviour that stranded sessions: a directory without the
        // owner-write bit refuses the unlink of its own children, so the bare
        // removal fails and the teardown worker retries it forever. (Root would
        // not be refused, but the gates run as an unprivileged user.)
        assert_eq!(
            std::fs::remove_dir_all(&root).unwrap_err().kind(),
            std::io::ErrorKind::PermissionDenied
        );

        remove_tree(&root, &|| false).unwrap();
        assert!(!root.exists());
    }

    #[test]
    fn the_permission_walk_stops_at_anything_that_is_not_a_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        let _unlock = UnlockOnDrop(outside.clone());
        std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o500)).unwrap();

        // A symlink to a directory is not itself a directory when its metadata is
        // read without following it, so the walk stops at the link instead of
        // rewriting a tree that is not being deleted.
        let link = tmp.path().join("link");
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        assert!(!grant_owner_access(&link, &|| false));
        assert_eq!(mode(&outside), 0o500);

        // A read-only file is unlinked through its parent, and a path that is not
        // there at all has nothing to grant.
        let file = tmp.path().join("file.txt");
        std::fs::write(&file, b"x").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o400)).unwrap();
        assert!(!grant_owner_access(&file, &|| false));
        assert!(!grant_owner_access(&tmp.path().join("absent"), &|| false));
        assert_eq!(mode(&file), 0o400);

        // A directory the owner can already use fully has nothing to grant, so a
        // `PermissionDenied` the walk cannot explain keeps its original error
        // rather than retrying the removal.
        let open = tmp.path().join("open");
        std::fs::create_dir_all(open.join("child")).unwrap();
        // Set explicitly rather than trusting the runner's umask to leave every
        // owner bit on.
        std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(!grant_owner_access(&open, &|| false));
    }

    #[test]
    fn removal_reports_every_other_outcome_unchanged() {
        let tmp = tempfile::tempdir().unwrap();
        let plain = tmp.path().join("plain");
        std::fs::create_dir_all(plain.join("child")).unwrap();
        remove_tree(&plain, &|| false).unwrap();
        assert!(!plain.exists());

        assert_eq!(
            remove_tree(&tmp.path().join("missing"), &|| false)
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::NotFound
        );

        // A `PermissionDenied` the repair cannot explain keeps its original
        // error: here the tree itself is fully usable and the refusal comes from
        // the container above it, which is not the teardown's to widen.
        let container = tmp.path().join("locked-container");
        let inside = container.join("session");
        std::fs::create_dir_all(inside.join("child")).unwrap();
        let _unlock = UnlockOnDrop(container.clone());
        std::fs::set_permissions(&container, std::fs::Permissions::from_mode(0o500)).unwrap();
        assert_eq!(
            remove_tree(&inside, &|| false).unwrap_err().kind(),
            std::io::ErrorKind::PermissionDenied
        );
        assert_eq!(mode(&container), 0o500);
    }

    #[test]
    fn orphan_session_entries_are_sorted_and_direct() {
        let tmp = tempfile::tempdir().unwrap();
        let container = tmp.path().join("sessions");
        std::fs::create_dir_all(container.join("zeta").join("nested")).unwrap();
        std::fs::create_dir_all(container.join("alpha")).unwrap();
        std::fs::write(container.join("marker"), b"not a worktree").unwrap();

        assert_eq!(
            SystemSessionWorktreeIo::unreported()
                .session_entries(&container)
                .unwrap(),
            ["alpha", "marker", "zeta"]
        );
        assert_eq!(
            SystemSessionWorktreeIo::unreported()
                .session_entries(&tmp.path().join("missing"))
                .unwrap(),
            [] as [std::string::String; 0]
        );
    }

    #[test]
    fn setup_commands_run_in_the_session_root_and_report_failure() {
        let session = tempfile::tempdir().unwrap();
        SystemSessionWorktreeIo::unreported()
            .run_setup_command(session.path(), "printf ready > setup-marker")
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(session.path().join("setup-marker")).unwrap(),
            "ready"
        );
        assert!(
            SystemSessionWorktreeIo::unreported()
                .run_setup_command(session.path(), "exit 7")
                .unwrap_err()
                .to_string()
                .contains("non-zero status")
        );
    }
    #[test]
    fn artifacts_are_created_ignored_and_preserved_before_real_worktree_removal() {
        for force in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path();
            for args in [
                vec!["init", "-b", "main"],
                vec![
                    "-c",
                    "user.name=Test",
                    "-c",
                    "user.email=test@example.com",
                    "commit",
                    "--allow-empty",
                    "-m",
                    "initial",
                ],
            ] {
                assert!(SystemGit.run(root, &args).unwrap().success);
            }
            let session = root.join(".usagi/sessions/test");
            SystemSessionWorktreeIo::unreported()
                .build_session_tree(&SystemGit, root, &session, "usagi/test", None)
                .unwrap();
            assert!(session.join("artifacts/.gitignore").is_file());
            std::fs::write(session.join("artifacts/report.md"), "retained result").unwrap();
            assert!(session.join(".work/.gitignore").is_file());
            assert_eq!(
                usagi_core::infrastructure::artifacts::list(&session, false).unwrap(),
                Vec::<String>::new()
            );
            std::fs::write(session.join("artifacts/.index.json"), r#"["report.md"]"#).unwrap();
            assert_eq!(
                SystemGit
                    .run(&session, &["status", "--porcelain"])
                    .unwrap()
                    .stdout
                    .trim(),
                ""
            );
            if force {
                std::fs::write(session.join("untracked.txt"), "discard").unwrap();
            }
            SystemSessionWorktreeIo::unreported()
                .remove_session_tree(&SystemGit, &session, force)
                .unwrap();
            assert!(!session.exists());
            let files = usagi_core::infrastructure::artifacts::list(root, true).unwrap();
            assert_eq!(files.len(), 1);
            assert_eq!(
                std::fs::read_to_string(root.join(&files[0])).unwrap(),
                "retained result"
            );
            // Idempotent teardown after the worktree has already gone.
            SystemSessionWorktreeIo::unreported()
                .remove_session_tree(&SystemGit, &session, force)
                .unwrap();
        }
    }

    #[test]
    fn mirrored_workspace_preserves_nested_artifacts_directories_and_repositories() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let directory = root.join("data/outputs");
        let repository = root.join("repositories/outputs");
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::create_dir_all(&repository).unwrap();
        std::fs::write(directory.join("input.txt"), "existing input").unwrap();
        std::fs::write(repository.join("source.txt"), "existing repository").unwrap();
        for args in [
            vec!["init", "-b", "main"],
            vec!["add", "source.txt"],
            vec![
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "-m",
                "initial",
            ],
        ] {
            assert!(SystemGit.run(&repository, &args).unwrap().success);
        }
        let session = root.join(".usagi/sessions/mirror");
        SystemSessionWorktreeIo::unreported()
            .build_session_tree(&SystemGit, root, &session, "usagi/mirror", None)
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(session.join("data/outputs/input.txt")).unwrap(),
            "existing input"
        );
        assert_eq!(
            std::fs::read_to_string(session.join("repositories/outputs/source.txt")).unwrap(),
            "existing repository"
        );
        assert!(session.join("repositories/outputs/.git").is_file());
        assert!(session.join("artifacts/.gitignore").is_file());
        SystemSessionWorktreeIo::unreported()
            .remove_session_tree(&SystemGit, &session, false)
            .unwrap();
        assert!(!session.exists());
        assert_eq!(
            std::fs::read_to_string(repository.join("source.txt")).unwrap(),
            "existing repository"
        );
    }

    #[test]
    fn artifacts_archive_failure_only_stops_unforced_worktree_removal() {
        for force in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let session = temp.path().join(".usagi/sessions/test");
            std::fs::create_dir_all(&session).unwrap();
            usagi_core::infrastructure::artifacts::prepare(&session).unwrap();
            std::fs::write(session.join("artifacts/report.md"), "keep").unwrap();
            let outside = temp.path().join("sentinel");
            std::fs::write(&outside, "keep outside").unwrap();
            std::os::unix::fs::symlink(&outside, session.join("artifacts/link")).unwrap();
            let result = SystemSessionWorktreeIo::unreported()
                .remove_session_tree(&SystemGit, &session, force);
            assert_eq!(result.is_ok(), force);
            assert_eq!(session.join("artifacts/report.md").exists(), !force);
            assert_eq!(session.exists(), !force);
            assert_eq!(std::fs::read_to_string(outside).unwrap(), "keep outside");
        }
    }

    #[test]
    fn artifact_preparation_failure_compensates_real_and_mirrored_worktrees() {
        for mirror in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path();
            let repository = if mirror {
                root.join("repository")
            } else {
                root.to_path_buf()
            };
            std::fs::create_dir_all(&repository).unwrap();
            std::fs::write(root.join("artifacts"), "project input").unwrap();
            for args in [
                vec!["init", "-b", "main"],
                vec!["add", "."],
                vec![
                    "-c",
                    "user.name=Test",
                    "-c",
                    "user.email=test@example.com",
                    "commit",
                    "--allow-empty",
                    "-m",
                    "initial",
                ],
            ] {
                assert!(SystemGit.run(&repository, &args).unwrap().success);
            }
            let session = root.join(".usagi/sessions/blocked");
            assert!(
                SystemSessionWorktreeIo::unreported()
                    .build_session_tree(&SystemGit, root, &session, "usagi/blocked", None)
                    .is_err()
            );
            assert!(
                !session.exists(),
                "failed {mirror:?} checkout must be rolled back"
            );
            assert_eq!(
                usagi_core::infrastructure::git::list_worktrees(&SystemGit, &repository)
                    .unwrap()
                    .len(),
                1
            );
            assert!(
                !SystemGit
                    .run(
                        &repository,
                        &["show-ref", "--verify", "refs/heads/usagi/blocked"]
                    )
                    .unwrap()
                    .success
            );
            assert_eq!(
                std::fs::read_to_string(root.join("artifacts")).unwrap(),
                "project input"
            );

            // Removing the naming collision allows reuse of the same branch/name.
            std::fs::remove_file(root.join("artifacts")).unwrap();
            if !mirror {
                assert!(SystemGit.run(&repository, &["add", "-u"]).unwrap().success);
                assert!(
                    SystemGit
                        .run(
                            &repository,
                            &[
                                "-c",
                                "user.name=Test",
                                "-c",
                                "user.email=test@example.com",
                                "commit",
                                "-m",
                                "remove collision"
                            ]
                        )
                        .unwrap()
                        .success
                );
            }
            SystemSessionWorktreeIo::unreported()
                .build_session_tree(&SystemGit, root, &session, "usagi/blocked", None)
                .unwrap();
            SystemSessionWorktreeIo::unreported()
                .remove_session_tree(&SystemGit, &session, false)
                .unwrap();
        }
    }

    /// Refuses the worktree named `refused` the way Git does, cannot run at all
    /// for the one named `unstartable`, and records every attempt.
    struct RefusingGit(std::cell::RefCell<Vec<Vec<String>>>);

    impl GitRunner for RefusingGit {
        fn run(&self, repo: &Path, args: &[&str]) -> anyhow::Result<GitOutput> {
            self.0
                .borrow_mut()
                .push(args.iter().map(ToString::to_string).collect());
            if repo.ends_with("unstartable") {
                anyhow::bail!("git could not be started");
            }
            let refused = repo.ends_with("refused");
            Ok(GitOutput {
                success: !refused,
                stdout: String::new(),
                stderr: if refused {
                    "fatal: cannot remove a locked working tree".to_owned()
                } else {
                    String::new()
                },
            })
        }
    }

    #[test]
    fn forced_removal_reports_go_to_the_injected_reporter_only() {
        let reports = Arc::new(std::sync::Mutex::new(Vec::new()));
        let io = SystemSessionWorktreeIo::new(Arc::new({
            let reports = Arc::clone(&reports);
            move |message: &str| reports.lock().unwrap().push(message.to_owned())
        }));
        io.report_effect("forced session removal overrides git for /session");
        assert_eq!(
            *reports.lock().unwrap(),
            ["forced session removal overrides git for /session"]
        );

        // The reportless boundary accepts the same call and tells nobody.
        SystemSessionWorktreeIo::unreported().report_effect("dropped");
        assert_eq!(reports.lock().unwrap().len(), 1);
    }

    #[test]
    fn only_a_forced_removal_continues_past_a_worktree_git_refuses() {
        let worktrees = [
            PathBuf::from("/session/first"),
            PathBuf::from("/session/refused"),
            PathBuf::from("/session/unstartable"),
            PathBuf::from("/session/last"),
        ];
        let reports = std::cell::RefCell::new(Vec::new());
        let report = |message: &str| reports.borrow_mut().push(message.to_owned());

        // Unforced, the first refusal ends the walk: the worktrees after it are
        // not even attempted, and the caller never reaches the tree removal.
        let git = RefusingGit(std::cell::RefCell::default());
        let error = remove_linked_worktrees(&git, &worktrees, false, &report, &|| false)
            .unwrap_err()
            .to_string();
        assert!(error.contains("cannot remove a locked working tree"));
        assert_eq!(
            *git.0.borrow(),
            [
                ["worktree", "remove", "--", "/session/first"],
                ["worktree", "remove", "--", "/session/refused"],
            ]
        );
        assert!(reports.borrow().is_empty());

        // A shutdown racing a refusal also stops a forced removal. Nothing
        // after the interrupted Git call should be attempted or reported.
        let git = RefusingGit(std::cell::RefCell::default());
        let cancelled = || git.0.borrow().len() == 2;
        let error =
            remove_linked_worktrees(&git, &worktrees, true, &report, &cancelled).unwrap_err();
        assert_eq!(
            error.downcast_ref::<std::io::Error>().unwrap().kind(),
            std::io::ErrorKind::Interrupted
        );
        assert_eq!(git.0.borrow().len(), 2);
        assert!(reports.borrow().is_empty());

        // Forced, every worktree is attempted and each refusal is reported
        // instead of returned.
        let git = RefusingGit(std::cell::RefCell::default());
        remove_linked_worktrees(&git, &worktrees, true, &report, &|| false).unwrap();
        assert_eq!(
            *git.0.borrow(),
            worktrees.map(|worktree| [
                "worktree".to_owned(),
                "remove".to_owned(),
                "--force".to_owned(),
                "--".to_owned(),
                worktree.display().to_string(),
            ])
        );
        assert_eq!(
            *reports.borrow(),
            [
                "forced session removal deletes /session/refused without git: \
                 git worktree remove failed: fatal: cannot remove a locked working tree",
                "forced session removal deletes /session/unstartable without git: \
                 git could not be started",
            ]
        );
    }
}

#[cfg(test)]
mod bounded_git_tests {
    use super::*;
    use std::ffi::OsStr;

    #[test]
    fn immutable_git_graph_disables_local_overrides_after_environment_confinement() {
        for (args, expected) in [
            (
                &["--no-replace-objects", "merge-base", "base", "head"][..],
                Some(OsStr::new("/dev/null")),
            ),
            (&["merge-base", "base", "head"][..], None),
        ] {
            let command = git_command(Path::new("/repo"), args);
            for name in ["GIT_GRAFT_FILE", "GIT_SHALLOW_FILE"] {
                let configured = command
                    .get_envs()
                    .find(|(key, _)| *key == name)
                    .and_then(|(_, value)| value);
                assert_eq!(configured, expected);
            }
        }
    }

    #[test]
    fn git_budget_bounds_observations_and_retains_nonzero_diagnostics() {
        assert_eq!(
            git_timeout(&["status", "--porcelain"]),
            Some(Duration::from_secs(2))
        );
        assert_eq!(
            git_timeout(&["worktree", "list"]),
            Some(Duration::from_secs(2))
        );
        assert_eq!(
            git_timeout(&[
                "--no-replace-objects",
                "merge-base",
                "--all",
                "base",
                "head"
            ]),
            Some(Duration::from_secs(2))
        );
        assert_eq!(
            git_timeout(&["for-each-ref", "refs/heads"]),
            Some(Duration::from_secs(2))
        );
        assert_eq!(
            git_timeout(&["show-ref", "--verify", "refs/heads/main"]),
            Some(Duration::from_secs(2))
        );
        assert_eq!(
            git_timeout(&["worktree", "add"]),
            Some(Duration::from_secs(30))
        );
        assert_eq!(git_timeout(&[]), Some(Duration::from_secs(30)));
        for args in [
            &["worktree", "remove", "--", "/session"][..],
            &["worktree", "remove", "--force", "--", "/session"][..],
            &["--no-replace-objects", "worktree", "remove", "/session"][..],
        ] {
            assert_eq!(git_timeout(args), None);
        }
        let result = bounded_git_output(Ok(ChildCommandOutput {
            success: false,
            stdout: vec![0xff],
            stderr: b"branch already exists".to_vec(),
        }))
        .unwrap();
        assert!(!result.success);
        assert_eq!(result.stdout, "\u{fffd}");
        assert_eq!(result.stderr, "branch already exists");
        for failure in [
            ChildOutputError::SpawnFailed,
            ChildOutputError::TimedOut,
            ChildOutputError::IncompleteOutput,
            ChildOutputError::OutputTooLarge,
            ChildOutputError::ObservationFailed,
        ] {
            assert!(bounded_git_output(Err(failure)).is_err());
        }
    }

    #[test]
    fn worktree_removal_waits_past_an_effect_deadline() {
        use std::time::Instant;

        struct ReleaseOnDrop(PathBuf);
        impl Drop for ReleaseOnDrop {
            fn drop(&mut self) {
                let _ = std::fs::write(&self.0, b"release");
            }
        }
        fn held_command(ready: &Path, release: &Path) -> Command {
            let mut command = Command::new("sh");
            command
                .args([
                    "-c",
                    "printf ready > \"$1\"; while [ ! -f \"$2\" ]; do sleep 0.01; done; printf removed; printf diagnostic >&2; exit 7",
                    "worktree-removal-fixture",
                ])
                .arg(ready)
                .arg(release);
            command
        }

        let temp = tempfile::tempdir().unwrap();
        let former_budget = Duration::from_millis(20);
        let error = execute_git_command(
            held_command(
                &temp.path().join("bounded-ready"),
                &temp.path().join("bounded-release"),
            ),
            Some(former_budget),
            &AtomicBool::new(false),
        )
        .unwrap_err();
        assert_eq!(error.downcast_ref(), Some(&ChildOutputError::TimedOut));

        std::thread::scope(|scope| {
            let ready = temp.path().join("removal-ready");
            let release = temp.path().join("removal-release");
            let command = held_command(&ready, &release);
            let worker = scope.spawn(move || {
                execute_git_command(
                    command,
                    git_timeout(&["worktree", "remove"]),
                    &AtomicBool::new(false),
                )
            });
            // Release before the scope joins, including when an assertion fails.
            let release = ReleaseOnDrop(release);
            let ready_deadline = Instant::now() + Duration::from_secs(5);
            while !ready.exists() && Instant::now() < ready_deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(ready.exists(), "the removal command must have started");
            let deadline = Instant::now() + former_budget * 2;
            while Instant::now() < deadline {
                assert!(
                    !worker.is_finished(),
                    "removal ended before it was released"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
            drop(release);
            let output = worker.join().unwrap().unwrap();
            assert!(!output.success);
            assert_eq!(output.stdout, "removed");
            assert_eq!(output.stderr, "diagnostic");
        });
    }

    #[test]
    fn workspace_repositories_come_from_the_shared_enumeration() {
        let temp = tempfile::tempdir().unwrap();
        let multi = temp.path().join("multi");
        std::fs::create_dir_all(multi.join("group/repo-a/.git")).unwrap();
        std::fs::create_dir_all(multi.join("repo-b/.git")).unwrap();
        let error = SystemSessionWorktreeIo::unreported()
            .with_shutdown(Arc::new(AtomicBool::new(true)))
            .workspace_repositories(&multi)
            .unwrap_err();
        assert_eq!(
            error.downcast_ref::<std::io::Error>().unwrap().kind(),
            std::io::ErrorKind::Interrupted
        );
        assert_eq!(
            SystemSessionWorktreeIo::unreported()
                .workspace_repositories(&multi)
                .unwrap(),
            vec![PathBuf::from("group/repo-a"), PathBuf::from("repo-b")]
        );
        assert_eq!(
            SystemSessionWorktreeIo::unreported()
                .workspace_repositories(&multi.join("repo-b"))
                .unwrap(),
            vec![PathBuf::new()]
        );
        assert!(is_confined_relative_symlink(Path::new("nested/file.txt")));
        assert!(!is_confined_relative_symlink(Path::new("/etc/passwd")));
        assert!(!is_confined_relative_symlink(Path::new("../outside")));
    }
}
