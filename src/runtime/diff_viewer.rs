//! Safe, bounded Git unified diff loader for the Home Diff overlay.

use std::collections::BTreeSet;
use std::path::{Component, Path};
use std::time::Duration;

use usagi_core::domain::presentation_text::{
    presentation_character_is_safe, sanitize_presentation_line,
};
use usagi_core::infrastructure::bounded_process::{
    ChildOutputObservation, ChildPolicy, observe_command_output,
};
use usagi_core::infrastructure::git::confined_git_command;
use usagi_tui::usecase::application::controller::{
    DiffDocument, DiffFile, DiffFileStatus, DiffLine, DiffLineKind, DiffMode,
};

use super::file_preview::FilePreviewError;

/// Maximum bytes retained from one `git diff` invocation.
pub(crate) const MAX_DIFF_BYTES: usize = 2 * 1024 * 1024;
/// Maximum files retained in one [`DiffDocument`].
pub(crate) const MAX_DIFF_FILES: usize = 200;
/// Maximum lines retained per file patch.
pub(crate) const MAX_DIFF_LINES_PER_FILE: usize = 2_000;

const DIFF_GIT_POLICY: ChildPolicy = ChildPolicy {
    timeout: Duration::from_secs(2),
    terminate_grace: Duration::from_millis(100),
    output_limit: MAX_DIFF_BYTES,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DiffViewerError {
    Unavailable,
    NotGitRepository,
    TooLarge,
    ScopeUnavailable,
}

impl DiffViewerError {
    pub(crate) const fn message(self) -> &'static str {
        match self {
            Self::Unavailable => "Git diff is unavailable.",
            Self::NotGitRepository => "This target is not a Git repository.",
            Self::TooLarge => "Diff output exceeds 2 MiB; inspect individual files with Preview.",
            Self::ScopeUnavailable => "The diff target changed or is unavailable. Reopen Git diff.",
        }
    }

    pub(crate) const fn error_id(self) -> &'static str {
        match self {
            Self::Unavailable => "diff-unavailable",
            Self::NotGitRepository => "diff-not-repo",
            Self::TooLarge => "diff-too-large",
            Self::ScopeUnavailable => "diff-scope",
        }
    }
}

/// Load a bounded Git unified diff for `root` in `mode`.
pub(crate) fn load_diff(root: &Path, mode: DiffMode) -> Result<DiffDocument, DiffViewerError> {
    let mut git = run_git;
    let mut reader = super::file_preview::read_file;
    load_diff_with(root, mode, &mut git, &mut reader)
}

fn run_git(root: &Path, arguments: &[&str]) -> ChildOutputObservation {
    let mut command = confined_git_command(root);
    command.args(arguments);
    observe_command_output(command, DIFF_GIT_POLICY)
}

type GitRunner<'a> = &'a mut dyn FnMut(&Path, &[&str]) -> ChildOutputObservation;
type UntrackedReader<'a> = &'a mut dyn FnMut(&Path, &str) -> Result<Vec<String>, FilePreviewError>;

fn load_diff_with(
    root: &Path,
    mode: DiffMode,
    run: GitRunner<'_>,
    read_untracked: UntrackedReader<'_>,
) -> Result<DiffDocument, DiffViewerError> {
    let has_head = probe_head_commit(root, run)?;
    let (base_label, diff_observation) = match (mode, has_head) {
        (_, false) => (
            "index".to_owned(),
            run(
                root,
                &[
                    "diff",
                    "--no-ext-diff",
                    "--no-textconv",
                    "--no-color",
                    "--unified=3",
                    "--cached",
                    "--",
                ],
            ),
        ),
        (DiffMode::WorkingTree, true) => (
            "HEAD".to_owned(),
            run(
                root,
                &[
                    "diff",
                    "--no-ext-diff",
                    "--no-textconv",
                    "--no-color",
                    "--unified=3",
                    "HEAD",
                    "--",
                ],
            ),
        ),
        (DiffMode::VsBase, true) => {
            let base = resolve_integration_base(root, run)?;
            let obs = if base == "HEAD" {
                run(
                    root,
                    &[
                        "diff",
                        "--no-ext-diff",
                        "--no-textconv",
                        "--no-color",
                        "--unified=3",
                        "HEAD",
                        "--",
                    ],
                )
            } else {
                run(
                    root,
                    &[
                        "diff",
                        "--no-ext-diff",
                        "--no-textconv",
                        "--no-color",
                        "--unified=3",
                        "--merge-base",
                        base,
                        "--",
                    ],
                )
            };
            (base.to_owned(), obs)
        }
    };

    let diff_bytes = match diff_observation {
        ChildOutputObservation::Success { stdout, .. } => stdout,
        ChildOutputObservation::OutputTooLarge => return Err(DiffViewerError::TooLarge),
        _ => return Err(DiffViewerError::Unavailable),
    };
    let (mut files, mut truncated) = parse_unified_diff(&String::from_utf8_lossy(&diff_bytes));

    let untracked = list_untracked_files(root, run)?;
    let mut existing = files
        .iter()
        .map(|file| file.path.clone())
        .collect::<BTreeSet<_>>();
    for path in untracked {
        if existing.contains(&path) {
            continue;
        }
        if files.len() >= MAX_DIFF_FILES {
            truncated = true;
            break;
        }
        existing.insert(path.clone());
        let (file, file_truncated) = synthesize_untracked_diff(root, &path, read_untracked);
        truncated |= file_truncated;
        files.push(file);
    }

    Ok(DiffDocument {
        mode,
        base_label,
        files,
        truncated,
    })
}

fn probe_head_commit(
    root: &Path,
    run: &mut dyn FnMut(&Path, &[&str]) -> ChildOutputObservation,
) -> Result<bool, DiffViewerError> {
    match run(root, &["rev-parse", "--verify", "--quiet", "HEAD^{commit}"]) {
        ChildOutputObservation::Success { .. } => Ok(true),
        ChildOutputObservation::ExitFailure => {
            match run(root, &["symbolic-ref", "--quiet", "HEAD"]) {
                ChildOutputObservation::Success { .. } => Ok(false),
                _ => Err(DiffViewerError::NotGitRepository),
            }
        }
        _ => Err(DiffViewerError::Unavailable),
    }
}

fn resolve_integration_base(
    root: &Path,
    run: &mut dyn FnMut(&Path, &[&str]) -> ChildOutputObservation,
) -> Result<&'static str, DiffViewerError> {
    for base in [
        "refs/remotes/origin/HEAD",
        "refs/heads/main",
        "refs/heads/master",
    ] {
        match run(root, &["merge-base", "HEAD", base]) {
            ChildOutputObservation::Success { .. } => return Ok(base),
            ChildOutputObservation::ExitFailure => {}
            _ => return Err(DiffViewerError::Unavailable),
        }
    }
    Ok("HEAD")
}

fn list_untracked_files(
    root: &Path,
    run: &mut dyn FnMut(&Path, &[&str]) -> ChildOutputObservation,
) -> Result<Vec<String>, DiffViewerError> {
    let ChildOutputObservation::Success { stdout, .. } =
        run(root, &["ls-files", "-z", "--others", "--exclude-standard"])
    else {
        return Err(DiffViewerError::Unavailable);
    };
    let mut paths = stdout
        .split(|byte| *byte == 0)
        .filter_map(|raw| std::str::from_utf8(raw).ok())
        .filter(|path| valid_relative_path(path))
        .filter(|path| path.chars().all(presentation_character_is_safe))
        .map(str::to_owned)
        .collect::<Vec<_>>();
    paths.sort();
    paths.dedup();
    Ok(paths)
}

fn valid_relative_path(path: &str) -> bool {
    !path.is_empty()
        && Path::new(path)
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
}

fn synthesize_untracked_diff(
    root: &Path,
    path: &str,
    read_untracked: UntrackedReader<'_>,
) -> (DiffFile, bool) {
    let mut lines = vec![DiffLine {
        kind: DiffLineKind::Header,
        text: format!("new untracked file {path}"),
    }];
    let mut hunk_lines = Vec::new();
    let mut additions = 0;
    let mut truncated = false;
    match read_untracked(root, path) {
        Ok(content) => {
            if !content.is_empty() {
                hunk_lines.push(lines.len());
                lines.push(DiffLine {
                    kind: DiffLineKind::Hunk,
                    text: format!("@@ -0,0 +1,{} @@", content.len()),
                });
            }
            for raw in content {
                if lines.len() >= MAX_DIFF_LINES_PER_FILE {
                    truncated = true;
                    break;
                }
                additions += 1;
                lines.push(DiffLine {
                    kind: DiffLineKind::Added,
                    text: format!("+{}", sanitize_presentation_line(&raw)),
                });
            }
        }
        Err(error) => {
            lines.push(DiffLine {
                kind: DiffLineKind::Header,
                text: format!("({})", error.message()),
            });
        }
    }
    (
        DiffFile {
            path: path.to_owned(),
            status: DiffFileStatus::Untracked,
            additions,
            deletions: 0,
            lines,
            hunk_lines,
        },
        truncated,
    )
}

/// Parse Git's `--no-color --unified=3` diff output into bounded [`DiffFile`]s.
pub(crate) fn parse_unified_diff(text: &str) -> (Vec<DiffFile>, bool) {
    let mut files: Vec<DiffFile> = Vec::new();
    let mut current: Option<DiffFile> = None;
    let mut truncated = false;
    let mut in_hunk = false;

    for raw_line in text.lines() {
        let line = sanitize_presentation_line(raw_line);
        if let Some(rest) = line.strip_prefix("diff --git ") {
            if let Some(finished) = current.take() {
                files.push(finished);
            }
            if files.len() >= MAX_DIFF_FILES {
                truncated = true;
                break;
            }
            in_hunk = false;
            current = Some(DiffFile {
                path: extract_diff_path(rest),
                status: DiffFileStatus::Modified,
                additions: 0,
                deletions: 0,
                lines: vec![DiffLine {
                    kind: DiffLineKind::Header,
                    text: line,
                }],
                hunk_lines: Vec::new(),
            });
            continue;
        }
        let Some(file) = current.as_mut() else {
            continue;
        };
        if !in_hunk {
            if line.starts_with("new file mode ") {
                file.status = DiffFileStatus::Added;
            } else if line.starts_with("deleted file mode ") {
                file.status = DiffFileStatus::Deleted;
            } else if let Some(target) = line.strip_prefix("rename to ") {
                file.status = DiffFileStatus::Renamed;
                file.path = unquote_git_path(target);
            } else if let Some(target) = line.strip_prefix("+++ b/") {
                file.path = unquote_git_path(target);
            } else if line.starts_with("@@ ") {
                in_hunk = true;
            }
        }
        if file.lines.len() >= MAX_DIFF_LINES_PER_FILE {
            truncated = true;
            continue;
        }
        let kind = classify_diff_line(&line, in_hunk);
        if kind == DiffLineKind::Hunk {
            file.hunk_lines.push(file.lines.len());
        } else if kind == DiffLineKind::Added {
            file.additions += 1;
        } else if kind == DiffLineKind::Removed {
            file.deletions += 1;
        }
        file.lines.push(DiffLine { kind, text: line });
    }

    if let Some(finished) = current {
        files.push(finished);
    }
    (files, truncated)
}

fn classify_diff_line(line: &str, in_hunk: bool) -> DiffLineKind {
    if line.starts_with("@@ ") {
        DiffLineKind::Hunk
    } else if !in_hunk {
        DiffLineKind::Header
    } else if line.starts_with('+') {
        DiffLineKind::Added
    } else if line.starts_with('-') {
        DiffLineKind::Removed
    } else {
        DiffLineKind::Context
    }
}

fn extract_diff_path(header_rest: &str) -> String {
    if let Some((_, b_part)) = header_rest.rsplit_once(" b/") {
        return unquote_git_path(b_part);
    }
    unquote_git_path(header_rest)
}

fn unquote_git_path(raw: &str) -> String {
    raw.strip_prefix('"')
        .and_then(|inner| inner.strip_suffix('"'))
        .unwrap_or(raw)
        .to_owned()
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::process::Command;

    use super::*;

    fn ok_stdout(text: &str) -> ChildOutputObservation {
        ChildOutputObservation::Success {
            stdout: text.as_bytes().to_vec(),
            stderr: Vec::new(),
        }
    }

    #[test]
    fn error_messages_and_ids_are_stable() {
        for (error, id) in [
            (DiffViewerError::Unavailable, "diff-unavailable"),
            (DiffViewerError::NotGitRepository, "diff-not-repo"),
            (DiffViewerError::TooLarge, "diff-too-large"),
            (DiffViewerError::ScopeUnavailable, "diff-scope"),
        ] {
            assert_eq!(error.error_id(), id);
            assert_ne!(error.message(), "");
        }
    }

    #[test]
    fn parse_unified_diff_handles_statuses_hunks_truncation_and_quotes() {
        use std::fmt::Write as _;

        let sample = "\
preamble ignored
diff --git a/src/mod.rs b/src/mod.rs
index 111..222 100644
--- a/src/mod.rs
+++ b/src/mod.rs
@@ -1,3 +1,3 @@
 fn a() {}
-let x = 1;
+let x = 2;
diff --git a/old.rs b/new.rs
similarity index 90%
rename from old.rs
rename to \"new.rs\"
diff --git a/added.rs b/added.rs
new file mode 100644
@@ -0,0 +1,1 @@
+pub const A: usize = 1;
diff --git a/removed.rs b/removed.rs
deleted file mode 100644
@@ -1,1 +0,0 @@
-gone
diff --git weird_header
";
        let (files, truncated) = parse_unified_diff(sample);
        assert!(!truncated);
        assert_eq!(files.len(), 5);
        assert_eq!(files[0].path, "src/mod.rs");
        assert_eq!(files[0].status, DiffFileStatus::Modified);
        assert_eq!((files[0].additions, files[0].deletions), (1, 1));
        assert_eq!(files[0].hunk_lines, vec![4]);
        assert_eq!(files[1].path, "new.rs");
        assert_eq!(files[1].status, DiffFileStatus::Renamed);
        assert_eq!(files[2].status, DiffFileStatus::Added);
        assert_eq!(files[3].status, DiffFileStatus::Deleted);
        assert_eq!(files[4].path, "weird_header");

        // File count cap sets truncated.
        let mut many_files = String::new();
        for i in 0..=MAX_DIFF_FILES {
            let _ = writeln!(many_files, "diff --git a/f{i}.txt b/f{i}.txt");
        }
        let (capped, was_truncated) = parse_unified_diff(&many_files);
        assert_eq!(capped.len(), MAX_DIFF_FILES);
        assert!(was_truncated);

        // Per-file line cap sets truncated.
        let mut long_file = String::from("diff --git a/big.txt b/big.txt\n@@ -0,0 +1,2100 @@\n");
        for i in 0..=MAX_DIFF_LINES_PER_FILE {
            let _ = writeln!(long_file, "+line {i}");
        }
        let (big, big_truncated) = parse_unified_diff(&long_file);
        assert_eq!(big[0].lines.len(), MAX_DIFF_LINES_PER_FILE);
        assert!(big_truncated);
    }

    fn stub_untracked_reader(_: &Path, path: &str) -> Result<Vec<String>, FilePreviewError> {
        match path {
            "empty.txt" => Ok(Vec::new()),
            "bin.dat" => Err(FilePreviewError::Binary),
            "long.txt" => Ok((0..=MAX_DIFF_LINES_PER_FILE)
                .map(|i| format!("l{i}"))
                .collect()),
            _ => Ok(vec!["x".to_owned()]),
        }
    }

    #[test]
    fn load_diff_with_covers_orphan_repo_and_probe_errors() {
        let root = Path::new("/repo");
        let mut reader = stub_untracked_reader;

        // Non-repo returns NotGitRepository.
        let mut not_repo = |_: &Path, _: &[&str]| ChildOutputObservation::ExitFailure;
        assert_eq!(
            load_diff_with(root, DiffMode::WorkingTree, &mut not_repo, &mut reader),
            Err(DiffViewerError::NotGitRepository)
        );

        // Probe timeout returns Unavailable.
        let mut timed_out = |_: &Path, _: &[&str]| ChildOutputObservation::TimedOut;
        assert_eq!(
            load_diff_with(root, DiffMode::WorkingTree, &mut timed_out, &mut reader),
            Err(DiffViewerError::Unavailable)
        );

        // Orphan branch with cached diff + untracked binary & large text file.
        let mut orphan_git = |_: &Path, args: &[&str]| match args {
            ["symbolic-ref", ..] => ok_stdout("refs/heads/main\n"),
            ["diff", ..] => ok_stdout(
                "diff --git a/staged.rs b/staged.rs\nnew file mode 100644\n@@ -0,0 +1,1 @@\n+hi\n",
            ),
            ["ls-files", ..] => ok_stdout("staged.rs\0empty.txt\0bin.dat\0long.txt\0ok.txt\0"),
            _ => ChildOutputObservation::ExitFailure,
        };
        let doc = load_diff_with(root, DiffMode::WorkingTree, &mut orphan_git, &mut reader)
            .expect("orphan diff");
        assert_eq!(doc.base_label, "index");
        assert!(doc.truncated);
        assert_eq!(doc.files.len(), 5);
        assert_eq!(doc.files[1].path, "bin.dat");
        assert_eq!(doc.files[2].path, "empty.txt");
        assert_eq!(doc.files[3].path, "long.txt");
        assert_eq!(doc.files[4].path, "ok.txt");
    }

    #[test]
    fn load_diff_with_covers_vs_base_errors_and_untracked_limits() {
        let root = Path::new("/repo");
        let mut reader = stub_untracked_reader;

        // VsBase resolves merge-base fallback to HEAD and handles OutputTooLarge & ls-files error.
        let mut too_large = |_: &Path, args: &[&str]| match args {
            ["rev-parse", ..] => ok_stdout("abc\n"),
            ["diff", ..] => ChildOutputObservation::OutputTooLarge,
            _ => ChildOutputObservation::ExitFailure,
        };
        assert_eq!(
            load_diff_with(root, DiffMode::VsBase, &mut too_large, &mut reader),
            Err(DiffViewerError::TooLarge)
        );

        let mut merge_base_err = |_: &Path, args: &[&str]| match args {
            ["rev-parse", ..] => ok_stdout("abc\n"),
            _ => ChildOutputObservation::TimedOut,
        };
        assert_eq!(
            load_diff_with(root, DiffMode::VsBase, &mut merge_base_err, &mut reader),
            Err(DiffViewerError::Unavailable)
        );

        let mut diff_err = |_: &Path, args: &[&str]| match args {
            ["rev-parse", ..] => ok_stdout("abc\n"),
            _ => ChildOutputObservation::ExitFailure,
        };
        assert_eq!(
            load_diff_with(root, DiffMode::WorkingTree, &mut diff_err, &mut reader),
            Err(DiffViewerError::Unavailable)
        );

        let mut ls_err = |_: &Path, args: &[&str]| match args {
            ["rev-parse", ..] => ok_stdout("abc\n"),
            ["merge-base", "HEAD", "refs/heads/main"] => ok_stdout("base\n"),
            ["diff", ..] => ok_stdout(""),
            ["ls-files", ..] => ChildOutputObservation::TimedOut,
            _ => ChildOutputObservation::ExitFailure,
        };
        assert_eq!(
            load_diff_with(root, DiffMode::VsBase, &mut ls_err, &mut reader),
            Err(DiffViewerError::Unavailable)
        );

        // Untracked file cap marks truncated.
        let many_untracked = (0..=MAX_DIFF_FILES)
            .map(|i| format!("u{i}.txt"))
            .collect::<Vec<_>>()
            .join("\0");
        let mut cap_untracked = |_: &Path, args: &[&str]| match args {
            ["rev-parse", ..] => ok_stdout("abc\n"),
            ["diff", ..] => ok_stdout(""),
            _ => ok_stdout(&many_untracked),
        };
        let capped = load_diff_with(root, DiffMode::WorkingTree, &mut cap_untracked, &mut reader)
            .expect("capped untracked");
        assert!(capped.truncated);
        assert_eq!(capped.files.len(), MAX_DIFF_FILES);
    }

    #[test]
    fn real_git_repository_loads_working_tree_and_vs_base_diffs() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let git = |args: &[&str]| {
            let status = Command::new("git")
                .current_dir(root)
                .args(args)
                .status()
                .expect("git");
            assert!(status.success(), "git {args:?} failed");
        };
        git(&["init", "-b", "main"]);
        git(&["config", "user.name", "Test"]);
        git(&["config", "user.email", "test@example.com"]);
        fs::write(root.join("tracked.txt"), "one\ntwo\n").unwrap();
        git(&["add", "tracked.txt"]);
        git(&["commit", "-m", "initial"]);

        git(&["checkout", "-b", "feature"]);
        fs::write(root.join("tracked.txt"), "one\nchanged\n").unwrap();
        git(&["commit", "-am", "branch change"]);

        // Clean working tree vs HEAD, dirty vs main.
        let clean_wt = load_diff(root, DiffMode::WorkingTree).unwrap();
        assert_eq!(clean_wt.base_label, "HEAD");
        assert_eq!(clean_wt.files, []);

        let vs_base = load_diff(root, DiffMode::VsBase).unwrap();
        assert_eq!(vs_base.base_label, "refs/heads/main");
        assert_eq!(vs_base.files.len(), 1);
        assert_eq!(vs_base.files[0].path, "tracked.txt");
        assert_eq!(
            (vs_base.files[0].additions, vs_base.files[0].deletions),
            (1, 1)
        );

        // Add working tree edit + untracked file.
        fs::write(root.join("tracked.txt"), "one\nchanged\nworking\n").unwrap();
        fs::write(root.join("notes.txt"), "fresh line\n").unwrap();
        let dirty_wt = load_diff(root, DiffMode::WorkingTree).unwrap();
        assert_eq!(dirty_wt.files.len(), 2);
        assert_eq!(dirty_wt.files[0].path, "tracked.txt");
        assert_eq!(dirty_wt.files[1].path, "notes.txt");
        assert_eq!(dirty_wt.files[1].status, DiffFileStatus::Untracked);
    }
}
