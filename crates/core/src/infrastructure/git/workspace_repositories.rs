//! Enumerates the Git repositories that make up one workspace.
//!
//! A workspace root is usually a repository itself. A mirror (Multi-Repo)
//! workspace is a plain directory that contains repositories instead, and every
//! session Git effect then happens once per contained repository. Session
//! create, session teardown and `usagi clean` all have to agree on which
//! repositories those are, so the walk lives here and nowhere else: a
//! repository that teardown visits but cleanup does not is exactly how a
//! `usagi/<name>` branch leaks for good.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use super::GitRunner;
use crate::domain::workspace_layout::STATE_DIR;

/// How Git resolves the work tree of a directory the walk enumerated as a
/// repository, for the cleanup inventory.
///
/// The walk only sees that a directory carries a `.git` entry. Git does not have
/// to agree that the entry is a repository: for a broken one it keeps looking
/// upwards and answers for whichever repository encloses the directory, which
/// may lie outside the workspace altogether.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepositoryResolution {
    /// The directory is the top level of its own work tree.
    TopLevel,
    /// Git answers for a work tree whose top level is above the directory.
    Enclosed,
    /// Git finds no work tree here at all.
    Unresolved,
}

/// Asks Git how it resolves the work tree of `directory`
/// ([`RepositoryResolution`]).
///
/// # Errors
///
/// Returns an error when the `git` process cannot be run. A Git that runs and
/// refuses is an answer, not an error.
pub fn resolve_repository(
    git: &dyn GitRunner,
    directory: &Path,
) -> anyhow::Result<RepositoryResolution> {
    Ok(probe_repository(git, directory)?.0)
}

pub(crate) fn probe_repository(
    git: &dyn GitRunner,
    directory: &Path,
) -> anyhow::Result<(RepositoryResolution, PathBuf)> {
    let probe = git.run(
        directory,
        &["rev-parse", "--is-inside-work-tree", "--show-cdup"],
    )?;
    let mut answers = probe.stdout.lines().map(str::trim);
    if !probe.success || answers.next() != Some("true") {
        return Ok((RepositoryResolution::Unresolved, directory.to_path_buf()));
    }
    if let Some(cdup) = answers.next().filter(|cdup| !cdup.is_empty()) {
        return Ok((RepositoryResolution::Enclosed, apply_cdup(directory, cdup)));
    }
    Ok((RepositoryResolution::TopLevel, directory.to_path_buf()))
}

fn apply_cdup(directory: &Path, cdup: &str) -> PathBuf {
    let mut root = directory.to_path_buf();
    for component in Path::new(cdup).components() {
        if component == std::path::Component::ParentDir {
            root.pop();
        }
    }
    root
}

/// The arguments of the probe behind [`nested_repository_refusal`].
pub const NESTED_REPOSITORY_PROBE: [&str; 3] = ["rev-parse", "--resolve-git-dir", ".git"];

/// Why Git must not act for a workspace in the nested `directory`, or `None`
/// when its `.git` entry designates a repository of its own.
///
/// Every caller that is about to run a session effect in an enumerated nested
/// directory asks this first. `--resolve-git-dir` validates exactly the entry
/// the walk saw and never looks upwards, so a repository, a linked worktree, a
/// submodule checkout and a bare repository behind a gitfile are all accepted,
/// while an empty or damaged `.git` is refused whether Git would then have
/// answered for an enclosing repository or for none.
///
/// # Errors
///
/// Returns an error when the `git` process cannot be run. A Git that runs and
/// refuses is an answer, not an error.
pub fn nested_repository_refusal(
    git: &dyn GitRunner,
    directory: &Path,
) -> anyhow::Result<Option<String>> {
    let probe = git.run(directory, &NESTED_REPOSITORY_PROBE)?;
    if probe.success {
        return Ok(None);
    }
    let detail = probe.stderr.lines().next().unwrap_or_default().trim();
    Ok(Some(format!(
        "Git does not accept its .git entry as a repository ({detail})"
    )))
}

/// Whether the `.git` entry of `directory` is a marker that cannot have been
/// meant as a repository: an empty file, or an empty directory.
///
/// Tools leave such markers in cache and vendored directories to stop Git from
/// looking further up. A session leaves a directory that carries one out; any
/// other `.git` entry Git refuses is a damaged repository, which is reported
/// rather than silently dropped from the session.
#[must_use]
pub fn is_stray_git_marker(directory: &Path) -> bool {
    let marker = directory.join(".git");
    match std::fs::symlink_metadata(&marker) {
        Ok(metadata) if metadata.file_type().is_file() => {
            metadata.len() <= 16 * 1024
                && std::fs::read_to_string(&marker).is_ok_and(|text| text.trim().is_empty())
        }
        Ok(metadata) if metadata.file_type().is_dir() => {
            std::fs::read_dir(&marker).is_ok_and(|mut entries| entries.next().is_none())
        }
        _ => false,
    }
}

/// Lists the repositories of `workspace_root` as paths relative to it.
///
/// A workspace that is itself a repository yields the single empty path. A
/// mirror workspace yields each contained repository, in a stable order; the
/// walk does not descend into a repository once found, and it skips `.git`,
/// usagi's own state directory and linked worktrees. A directory that holds no
/// repository at all also yields the single empty path, so callers address the
/// root and let Git report that it is not a repository.
///
/// # Errors
///
/// Returns an error when a directory entry cannot be read.
pub fn workspace_repositories(workspace_root: &Path) -> std::io::Result<Vec<PathBuf>> {
    workspace_repositories_with_check(workspace_root, &|| Ok(()))
}

/// Like [`workspace_repositories`], checking for interruption before starting
/// and between entries, including while reading a single large directory.
///
/// # Errors
///
/// Propagates a failed check or directory entry read without returning a
/// partial repository inventory.
pub fn workspace_repositories_with_check(
    workspace_root: &Path,
    check: &dyn Fn() -> std::io::Result<()>,
) -> std::io::Result<Vec<PathBuf>> {
    discover(workspace_root, false, check)
}

fn discover(
    workspace_root: &Path,
    linked_worktrees: bool,
    check: &dyn Fn() -> std::io::Result<()>,
) -> std::io::Result<Vec<PathBuf>> {
    check()?;
    if is_repo_root(workspace_root) {
        return Ok(vec![PathBuf::new()]);
    }
    let mut repositories = Vec::new();
    collect(
        workspace_root,
        Path::new(""),
        linked_worktrees,
        &mut repositories,
        check,
    )?;
    if repositories.is_empty() {
        repositories.push(PathBuf::new());
    }
    Ok(repositories)
}

/// Lists every Git checkout of `workspace_root`: the repositories
/// [`workspace_repositories`] yields plus the linked worktrees that walk skips.
///
/// Session effects address repositories only, because a linked worktree's
/// branches belong to a repository that lives elsewhere. A gate that protects
/// Git authority cannot skip them: such a worktree keeps its Git common
/// directory outside the workspace, which is exactly the directory a read-only
/// workspace does not cover. Both views come from the same walk, so they agree
/// on everything except the linked worktrees.
///
/// # Errors
///
/// Returns an error when a directory entry cannot be read.
pub fn workspace_checkouts(workspace_root: &Path) -> std::io::Result<Vec<PathBuf>> {
    discover(workspace_root, true, &|| Ok(()))
}

/// Joins a path returned by [`workspace_repositories`] onto its base.
///
/// The empty relative path names the base itself; `Path::join` would instead
/// append a trailing separator, which no longer compares equal to the base.
#[must_use]
pub fn join_repository(base: &Path, relative: &Path) -> PathBuf {
    if relative.as_os_str().is_empty() {
        base.to_path_buf()
    } else {
        base.join(relative)
    }
}

/// Whether `path` is the top of a repository or of a linked worktree.
#[must_use]
pub fn is_repo_root(path: &Path) -> bool {
    path.join(".git").exists()
}

/// The top-level Git repository root that Git resolves for `path`, or `path`
/// itself when `path` is outside any Git work tree.
///
/// Using [`probe_repository`] instead of checking for a `.git` path on disk
/// guarantees that sibling discovery, inventory observation, and pre-delete
/// cross-workspace checks agree even when a subdirectory or ancestor carries a
/// stray or damaged `.git` entry that Git ignores while walking upwards.
///
/// # Errors
///
/// Returns an error when the `git` process cannot be run so callers fail
/// closed rather than narrowing cross-workspace branch protection.
pub fn repository_anchor(git: &dyn GitRunner, path: &Path) -> anyhow::Result<PathBuf> {
    match probe_repository(git, path)? {
        (RepositoryResolution::TopLevel | RepositoryResolution::Enclosed, toplevel) => Ok(toplevel),
        (RepositoryResolution::Unresolved, _) => Ok(path.to_path_buf()),
    }
}

/// Whether a directory entry is never mirrored into a session tree.
#[must_use]
pub fn is_unmirrored_entry(name: &OsStr) -> bool {
    name == OsStr::new(".git") || name == OsStr::new(STATE_DIR)
}

/// Whether `path` is a linked worktree whose `.git` file, administrative
/// directory and backlink all agree.
///
/// Anything less — an empty `.git` file, a pointer without `gitdir:`, a pointer
/// that no repository registers — is not a worktree Git can operate on, and is
/// treated as ordinary content.
#[must_use]
pub fn is_linked_worktree(path: &Path) -> bool {
    let marker = path.join(".git");
    let Ok(marker_canonical) = marker.canonicalize() else {
        return false;
    };
    let Some(git_dir) = read_linked_git_pointer(&marker, Some("gitdir:"), path) else {
        return false;
    };
    let Some(common_dir) = read_linked_git_pointer(&git_dir.join("commondir"), None, &git_dir)
    else {
        return false;
    };
    if git_dir.parent() != common_dir.join("worktrees").canonicalize().ok().as_deref() {
        return false;
    }
    read_linked_git_pointer(&git_dir.join("gitdir"), None, &git_dir)
        .is_some_and(|backlink| backlink == marker_canonical)
}

fn collect(
    directory: &Path,
    relative_prefix: &Path,
    linked_worktrees: bool,
    repositories: &mut Vec<PathBuf>,
    check: &dyn Fn() -> std::io::Result<()>,
) -> std::io::Result<()> {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return Ok(());
    };
    let mut sorted = Vec::new();
    for entry in entries {
        check()?;
        sorted.push(entry?);
    }
    sorted.sort_by_key(std::fs::DirEntry::file_name);
    for entry in sorted {
        check()?;
        let name = entry.file_name();
        if is_unmirrored_entry(&name) {
            continue;
        }
        let path = entry.path();
        if !entry.file_type()?.is_dir() || (!linked_worktrees && is_linked_worktree(&path)) {
            continue;
        }
        let relative = relative_prefix.join(&name);
        if is_repo_root(&path) {
            repositories.push(relative);
        } else {
            collect(&path, &relative, linked_worktrees, repositories, check)?;
        }
    }
    Ok(())
}

pub(crate) fn read_linked_git_pointer(
    path: &Path,
    prefix: Option<&str>,
    relative_to: &Path,
) -> Option<PathBuf> {
    let metadata = std::fs::symlink_metadata(path).ok()?;
    if !metadata.file_type().is_file() || metadata.len() > 16 * 1024 {
        return None;
    }
    let contents = std::fs::read_to_string(path).ok()?;
    let trimmed = contents.trim();
    let target = match prefix {
        Some(prefix) => trimmed.strip_prefix(prefix)?.trim(),
        None => trimmed,
    };
    if target.is_empty() {
        return None;
    }
    relative_to.join(target).canonicalize().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linked_worktree_marker_must_be_a_valid_non_symlink_gitdir_pointer_with_backlink() {
        let temp = tempfile::tempdir().unwrap();
        let common = temp.path().join("repo/.git");
        let git_dir = common.join("worktrees/work");
        let worktree = temp.path().join("repo/.usagi/sessions/work");
        std::fs::create_dir_all(&git_dir).unwrap();
        std::fs::create_dir_all(&worktree).unwrap();

        assert!(!is_linked_worktree(&worktree));

        let marker = worktree.join(".git");
        std::fs::create_dir(&marker).unwrap();
        assert!(!is_linked_worktree(&worktree));
        std::fs::remove_dir(&marker).unwrap();

        std::fs::write(&marker, "not-a-gitdir\n").unwrap();
        assert!(!is_linked_worktree(&worktree));

        std::fs::write(&marker, "gitdir:   \n").unwrap();
        assert!(!is_linked_worktree(&worktree));

        std::fs::write(&marker, vec![b'a'; 16 * 1024 + 1]).unwrap();
        assert!(!is_linked_worktree(&worktree));
        std::fs::remove_file(&marker).unwrap();

        let target = temp.path().join("real-marker");
        std::fs::write(&target, format!("gitdir: {}\n", git_dir.display())).unwrap();
        std::os::unix::fs::symlink(&target, &marker).unwrap();
        assert!(!is_linked_worktree(&worktree));
        std::fs::remove_file(&marker).unwrap();

        std::fs::write(&marker, format!("gitdir: {}\n", git_dir.display())).unwrap();
        assert!(!is_linked_worktree(&worktree));

        std::fs::write(git_dir.join("commondir"), "..\n").unwrap();
        assert!(!is_linked_worktree(&worktree));

        std::fs::write(git_dir.join("commondir"), "../..\n").unwrap();
        assert!(!is_linked_worktree(&worktree));

        std::fs::write(git_dir.join("gitdir"), format!("{}\n", target.display())).unwrap();
        assert!(!is_linked_worktree(&worktree));

        std::fs::write(git_dir.join("gitdir"), format!("{}\n", marker.display())).unwrap();
        assert!(is_linked_worktree(&worktree));

        // After a valid worktree is established, verify size boundary and
        // non-symlink enforcement independently of missing admin files.
        let mut padded = format!("gitdir: {}\n", git_dir.display()).into_bytes();
        padded.resize(16 * 1024, b' ');
        std::fs::write(&marker, &padded).unwrap();
        assert!(is_linked_worktree(&worktree));
        padded.push(b' ');
        std::fs::write(&marker, &padded).unwrap();
        assert!(!is_linked_worktree(&worktree));

        std::fs::remove_file(&marker).unwrap();
        std::fs::write(&target, format!("gitdir: {}\n", git_dir.display())).unwrap();
        std::fs::write(git_dir.join("gitdir"), format!("{}\n", target.display())).unwrap();
        std::os::unix::fs::symlink(&target, &marker).unwrap();
        assert!(!is_linked_worktree(&worktree));
    }

    #[test]
    fn workspace_repositories_propagates_interruption_during_nested_discovery() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("group/a/.git")).unwrap();
        std::fs::create_dir_all(root.path().join("group/b/.git")).unwrap();
        // Interrupt while reading group/, then after collecting its first
        // repository. Neither path may return a partial inventory.
        for limit in [3u8, 6] {
            let remaining = std::cell::Cell::new(limit);
            let error = workspace_repositories_with_check(root.path(), &|| {
                let Some(next) = remaining.get().checked_sub(1) else {
                    return Err(std::io::ErrorKind::Interrupted.into());
                };
                remaining.set(next);
                Ok(())
            })
            .unwrap_err();
            assert_eq!(error.kind(), std::io::ErrorKind::Interrupted);
        }
    }

    #[test]
    fn workspace_repositories_enumerates_single_multi_and_non_git_workspaces() {
        let temp = tempfile::tempdir().unwrap();
        let single = temp.path().join("single");
        std::fs::create_dir_all(single.join(".git")).unwrap();
        assert_eq!(
            workspace_repositories(&single).unwrap(),
            vec![PathBuf::new()]
        );

        let non_git = temp.path().join("non-git");
        std::fs::create_dir_all(&non_git).unwrap();
        assert_eq!(
            workspace_repositories(&non_git).unwrap(),
            vec![PathBuf::new()]
        );
        assert_eq!(
            workspace_repositories(&temp.path().join("missing")).unwrap(),
            vec![PathBuf::new()]
        );

        let multi = temp.path().join("multi");
        std::fs::create_dir_all(multi.join(".usagi/sessions/ignored/.git")).unwrap();
        std::fs::create_dir_all(multi.join("group/repo-a/.git")).unwrap();
        std::fs::create_dir_all(multi.join("repo-b/.git")).unwrap();
        let linked = multi.join("linked");
        let linked_git_dir = multi.join("repo-b/.git/worktrees/linked");
        std::fs::create_dir_all(&linked).unwrap();
        std::fs::create_dir_all(&linked_git_dir).unwrap();
        let linked_marker = linked.join(".git");
        std::fs::write(
            &linked_marker,
            format!("gitdir: {}\n", linked_git_dir.display()),
        )
        .unwrap();
        std::fs::write(linked_git_dir.join("commondir"), "../..\n").unwrap();
        std::fs::write(
            linked_git_dir.join("gitdir"),
            format!("{}\n", linked_marker.display()),
        )
        .unwrap();
        std::fs::write(multi.join("note.txt"), "text").unwrap();
        assert_eq!(
            workspace_repositories(&multi).unwrap(),
            vec![PathBuf::from("group/repo-a"), PathBuf::from("repo-b")]
        );
        // The checkout view differs only by the linked worktree it keeps.
        assert_eq!(
            workspace_checkouts(&multi).unwrap(),
            vec![
                PathBuf::from("group/repo-a"),
                PathBuf::from("linked"),
                PathBuf::from("repo-b")
            ]
        );
        for same in [&single, &non_git] {
            assert_eq!(workspace_checkouts(same).unwrap(), vec![PathBuf::new()]);
        }
    }

    struct Unrunnable;

    impl GitRunner for Unrunnable {
        fn run(&self, _repo: &Path, _args: &[&str]) -> anyhow::Result<super::super::GitOutput> {
            anyhow::bail!("git could not be started")
        }
    }

    #[test]
    fn git_decides_whether_an_enumerated_directory_is_its_own_repository() {
        use crate::infrastructure::git::testkit::{FakeGitRunner, fail, ok};

        let resolve = |output| {
            let git = FakeGitRunner::new(vec![output]);
            let resolution = resolve_repository(&git, Path::new("/ws/alpha")).unwrap();
            assert_eq!(
                git.calls.borrow().as_slice(),
                [["rev-parse", "--is-inside-work-tree", "--show-cdup"]]
            );
            resolution
        };
        assert_eq!(resolve(ok("true\n\n")), RepositoryResolution::TopLevel);
        assert_eq!(resolve(ok("true")), RepositoryResolution::TopLevel);
        assert_eq!(resolve(ok("true\n../\n")), RepositoryResolution::Enclosed);
        assert_eq!(resolve(ok("false\n")), RepositoryResolution::Unresolved);
        assert_eq!(
            resolve(fail("fatal: not a git repository")),
            RepositoryResolution::Unresolved
        );
        assert!(resolve_repository(&Unrunnable, Path::new("/ws/alpha")).is_err());
    }

    #[test]
    fn a_nested_directory_is_refused_unless_its_git_entry_is_a_repository() {
        use crate::infrastructure::git::testkit::{FakeGitRunner, fail, ok};

        let accepted = FakeGitRunner::new(vec![ok(".git\n")]);
        assert_eq!(
            nested_repository_refusal(&accepted, Path::new("/ws/alpha")).unwrap(),
            None
        );
        assert_eq!(
            accepted.calls.borrow().as_slice(),
            [["rev-parse", "--resolve-git-dir", ".git"]]
        );

        let refused = FakeGitRunner::new(vec![fail(
            "fatal: invalid gitfile format: .git\nhint: ignored\n",
        )]);
        assert_eq!(
            nested_repository_refusal(&refused, Path::new("/ws/alpha")).unwrap(),
            Some(
                "Git does not accept its .git entry as a repository \
                 (fatal: invalid gitfile format: .git)"
                    .to_owned()
            )
        );
        assert!(nested_repository_refusal(&Unrunnable, Path::new("/ws/alpha")).is_err());
    }

    #[test]
    fn only_an_empty_git_file_or_directory_is_a_stray_marker() {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path();
        let marker = directory.join(".git");
        // Nothing there at all.
        assert!(!is_stray_git_marker(directory));

        std::fs::write(&marker, "").unwrap();
        assert!(is_stray_git_marker(directory));
        std::fs::write(&marker, " \n").unwrap();
        assert!(is_stray_git_marker(directory));
        std::fs::write(&marker, "gitdir: ../elsewhere\n").unwrap();
        assert!(!is_stray_git_marker(directory));
        std::fs::write(&marker, vec![b' '; 16 * 1024]).unwrap();
        assert!(is_stray_git_marker(directory));
        std::fs::write(&marker, vec![b' '; 16 * 1024 + 1]).unwrap();
        assert!(!is_stray_git_marker(directory));
        std::fs::write(&marker, [0xff, 0xfe]).unwrap();
        assert!(!is_stray_git_marker(directory));
        std::fs::remove_file(&marker).unwrap();

        std::fs::create_dir(&marker).unwrap();
        assert!(is_stray_git_marker(directory));
        std::fs::write(marker.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        assert!(!is_stray_git_marker(directory));
        std::fs::remove_dir_all(&marker).unwrap();

        // A symlink is neither, even when it points at an empty directory.
        let empty_target = directory.join("empty-target");
        std::fs::create_dir(&empty_target).unwrap();
        std::os::unix::fs::symlink(&empty_target, &marker).unwrap();
        assert!(!is_stray_git_marker(directory));
        std::fs::remove_file(&marker).unwrap();
        std::os::unix::fs::symlink(directory.join("missing"), &marker).unwrap();
        assert!(!is_stray_git_marker(directory));
    }

    #[test]
    fn the_empty_relative_path_names_the_base_itself() {
        use crate::infrastructure::git::testkit::{FakeGitRunner, fail, ok};

        struct ErrorGit;
        impl GitRunner for ErrorGit {
            fn run(
                &self,
                _repo: &Path,
                _args: &[&str],
            ) -> anyhow::Result<crate::infrastructure::git::GitOutput> {
                anyhow::bail!("git unavailable")
            }
        }

        let base = Path::new("/workspace");
        assert_eq!(join_repository(base, Path::new("")), base);
        assert_eq!(
            join_repository(base, Path::new("group/repo")),
            Path::new("/workspace/group/repo")
        );
        let git = FakeGitRunner::new(vec![
            ok("true\n"),
            ok("true\n../../\n"),
            fail("not a git repository"),
        ]);
        assert_eq!(
            repository_anchor(&git, Path::new("/monorepo")).unwrap(),
            PathBuf::from("/monorepo")
        );
        assert_eq!(
            repository_anchor(&git, Path::new("/monorepo/packages/frontend")).unwrap(),
            PathBuf::from("/monorepo")
        );
        assert_eq!(
            repository_anchor(&git, Path::new("/outside")).unwrap(),
            PathBuf::from("/outside")
        );
        assert!(repository_anchor(&ErrorGit, Path::new("/nonexistent/ws")).is_err());
        assert_eq!(
            apply_cdup(Path::new("/repo/packages/frontend"), "./../"),
            PathBuf::from("/repo/packages")
        );
    }
}
