//! Read-only Git diff summaries for session sidebars.

use std::path::Path;

use anyhow::Result;

use super::runner::GitRunner;

/// A session's cumulative working-tree difference from its integration base.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffStatus {
    /// The resolved comparison ref (`origin/main` when available).
    pub base: String,
    /// Commits carried only by the session branch.
    pub ahead: usize,
    /// Commits the integration base carries but the session lacks.
    pub behind: usize,
    /// Added lines, including committed and working-tree changes.
    pub added: usize,
    /// Removed lines, including committed and working-tree changes.
    pub removed: usize,
}

/// The runner call itself is an IO boundary. The query's parsing and fallback
/// policy remains covered below; process-spawn failure is propagated unchanged.
fn run(runner: &dyn GitRunner, repo: &Path, args: &[&str]) -> Result<super::runner::GitOutput> {
    runner.run(repo, args)
}

fn safe_git_ref_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('-')
        && !name.chars().any(char::is_control)
        && !name.chars().any(char::is_whitespace)
}

/// Inspect a worktree without changing it.
///
/// `origin/HEAD` is preferred so the result follows the remote integration
/// branch. A repository without that symbolic ref falls back to `main`.
/// Detached heads, the integration branch itself, and unreadable repositories
/// deliberately return `None`: the sidebar then stays quiet rather than
/// presenting invented Git state.
///
/// # Errors
///
/// Returns an error only when a Git subprocess cannot be spawned.
pub fn diff_status(runner: &dyn GitRunner, repo: &Path) -> Result<Option<DiffStatus>> {
    let branch = run(runner, repo, &["rev-parse", "--abbrev-ref", "HEAD"])?;
    if !branch.success {
        return Ok(None);
    }
    let branch = branch.stdout.trim();
    if !safe_git_ref_name(branch) || branch == "HEAD" {
        return Ok(None);
    }

    let remote = run(
        runner,
        repo,
        &["symbolic-ref", "--short", "refs/remotes/origin/HEAD"],
    )?;
    let base = if remote.success {
        let name = remote.stdout.trim();
        safe_git_ref_name(name).then(|| name.to_owned())
    } else {
        Some("main".to_owned())
    };
    let Some(base) = base else { return Ok(None) };
    if branch == base.strip_prefix("origin/").unwrap_or(&base) {
        return Ok(None);
    }

    let range = format!("{base}...{branch}");
    let counts = run(
        runner,
        repo,
        &[
            "rev-list",
            "--left-right",
            "--count",
            "--end-of-options",
            &range,
            "--",
        ],
    )?;
    if !counts.success {
        return Ok(None);
    }
    let mut counts = counts.stdout.split_whitespace();
    let Some(behind) = counts.next().and_then(|count| count.parse().ok()) else {
        return Ok(None);
    };
    let Some(ahead) = counts.next().and_then(|count| count.parse().ok()) else {
        return Ok(None);
    };

    let stat = run(
        runner,
        repo,
        &[
            "diff",
            "--no-ext-diff",
            "--no-textconv",
            "--numstat",
            "--merge-base",
            "--end-of-options",
            &base,
            "--",
        ],
    )?;
    if !stat.success {
        return Ok(None);
    }
    let (added, removed) = stat.stdout.lines().fold((0, 0), |(added, removed), line| {
        let mut fields = line.split('\t');
        match (
            fields.next().and_then(|field| field.parse::<usize>().ok()),
            fields.next().and_then(|field| field.parse::<usize>().ok()),
        ) {
            (Some(additions), Some(deletions)) => (added + additions, removed + deletions),
            _ => (added, removed),
        }
    });
    Ok(Some(DiffStatus {
        base,
        ahead,
        behind,
        added,
        removed,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::infrastructure::git::testkit::{FakeGitRunner, fail, ok};
    use anyhow::anyhow;
    use std::cell::Cell;

    struct BrokenGit;

    struct BrokenAfter {
        fail_at: usize,
        calls: Cell<usize>,
    }

    impl GitRunner for BrokenGit {
        fn run(&self, _repo: &Path, _args: &[&str]) -> Result<super::super::runner::GitOutput> {
            Err(anyhow!("git is unavailable"))
        }
    }

    impl BrokenAfter {
        fn new(successful_calls: usize) -> Self {
            Self {
                fail_at: successful_calls,
                calls: Cell::new(0),
            }
        }
    }

    impl GitRunner for BrokenAfter {
        fn run(&self, _repo: &Path, _args: &[&str]) -> Result<super::super::runner::GitOutput> {
            let call = self.calls.get();
            if call >= self.fail_at {
                return Err(anyhow!("git is unavailable"));
            }
            self.calls.set(call + 1);
            Ok(super::super::runner::GitOutput {
                success: true,
                stdout: match call {
                    0 => "topic".to_owned(),
                    1 => "origin/main".to_owned(),
                    _ => "1 1".to_owned(),
                },
                stderr: String::new(),
            })
        }
    }

    #[test]
    fn prefers_remote_base_and_counts_commits_and_lines() {
        let git = FakeGitRunner::new(vec![
            ok("topic\n"),
            ok("origin/main\n"),
            ok("3\t2\n"),
            ok("4\t1\ta.rs\n-\t-\tbinary\n2\t5\tb.rs\n"),
        ]);
        assert_eq!(
            diff_status(&git, Path::new("/repo")).unwrap(),
            Some(DiffStatus {
                base: "origin/main".into(),
                ahead: 2,
                behind: 3,
                added: 6,
                removed: 6,
            })
        );
        assert_eq!(
            git.calls.borrow()[2],
            vec![
                "rev-list",
                "--left-right",
                "--count",
                "--end-of-options",
                "origin/main...topic",
                "--"
            ]
        );
        assert_eq!(
            git.calls.borrow()[3],
            vec![
                "diff",
                "--no-ext-diff",
                "--no-textconv",
                "--numstat",
                "--merge-base",
                "--end-of-options",
                "origin/main",
                "--"
            ]
        );
    }

    #[test]
    fn rejects_option_like_or_control_char_branch_and_base_names() {
        let repo = Path::new("/repo");
        for bad_branch in ["--ext-diff\n", "-p\n", "feat\x07bad\n", "feat bad\n"] {
            let git = FakeGitRunner::new(vec![ok(bad_branch)]);
            assert_eq!(diff_status(&git, repo).unwrap(), None);
            assert_eq!(git.calls.borrow().len(), 1);
        }
        for bad_base in [
            "--output=/tmp/pwn\n",
            "origin/main\x1b\n",
            "origin/bad name\n",
        ] {
            let git = FakeGitRunner::new(vec![ok("topic\n"), ok(bad_base)]);
            assert_eq!(diff_status(&git, repo).unwrap(), None);
            assert_eq!(git.calls.borrow().len(), 2);
        }
    }

    #[test]
    fn falls_back_to_main_and_hides_unavailable_or_base_states() {
        let local = FakeGitRunner::new(vec![ok("topic\n"), fail("no origin"), ok("0 1"), ok("")]);
        assert_eq!(
            diff_status(&local, Path::new("/repo"))
                .unwrap()
                .unwrap()
                .base,
            "main"
        );
        let base = FakeGitRunner::new(vec![ok("main\n"), fail("no origin")]);
        assert_eq!(diff_status(&base, Path::new("/repo")).unwrap(), None);
        let detached = FakeGitRunner::new(vec![ok("HEAD\n")]);
        assert_eq!(diff_status(&detached, Path::new("/repo")).unwrap(), None);
    }

    #[test]
    fn hides_every_incomplete_git_query_without_failing_the_sidebar() {
        let repo = Path::new("/repo");
        assert!(diff_status(&BrokenGit, repo).is_err());
        assert!(diff_status(&BrokenAfter::new(1), repo).is_err());
        assert!(diff_status(&BrokenAfter::new(2), repo).is_err());
        assert!(diff_status(&BrokenAfter::new(3), repo).is_err());

        let branch_failure = FakeGitRunner::new(vec![fail("not a repository")]);
        assert_eq!(diff_status(&branch_failure, repo).unwrap(), None);
        let remote_without_name = FakeGitRunner::new(vec![ok("topic"), ok("")]);
        assert_eq!(diff_status(&remote_without_name, repo).unwrap(), None);
        let count_failure =
            FakeGitRunner::new(vec![ok("topic"), ok("origin/main"), fail("bad range")]);
        assert_eq!(diff_status(&count_failure, repo).unwrap(), None);
        let missing_behind = FakeGitRunner::new(vec![ok("topic"), ok("origin/main"), ok("x 1")]);
        assert_eq!(diff_status(&missing_behind, repo).unwrap(), None);
        let missing_ahead = FakeGitRunner::new(vec![ok("topic"), ok("origin/main"), ok("1")]);
        assert_eq!(diff_status(&missing_ahead, repo).unwrap(), None);
        let stat_failure = FakeGitRunner::new(vec![
            ok("topic"),
            ok("origin/main"),
            ok("1 2"),
            fail("bad diff"),
        ]);
        assert_eq!(diff_status(&stat_failure, repo).unwrap(), None);
    }
}
