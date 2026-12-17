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
    // Git walks up from -C, including when a session loses its .git file.
    // Only an actual worktree root has an empty prefix inside a worktree.
    check_diff_root(run_git(
        root,
        &["rev-parse", "--is-inside-work-tree", "--show-prefix"],
    ))?;
    let mut git = run_git;
    let mut reader = super::file_preview::read_file;
    load_diff_with(root, mode, &mut git, &mut reader)
}

fn check_diff_root(result: ChildOutputObservation) -> Result<(), DiffViewerError> {
    match result {
        ChildOutputObservation::Success { stdout, .. } if stdout == b"true\n\n" => Ok(()),
        ChildOutputObservation::Success { .. } | ChildOutputObservation::ExitFailure => {
            Err(DiffViewerError::NotGitRepository)
        }
        _ => Err(DiffViewerError::Unavailable),
    }
}

fn run_git(root: &Path, arguments: &[&str]) -> ChildOutputObservation {
    let mut command = confined_git_command(root);
    command.args(["-c", "core.quotePath=false"]);
    command.args(arguments);
    observe_command_output(command, DIFF_GIT_POLICY)
}

type GitRunner<'a> = &'a mut dyn FnMut(&Path, &[&str]) -> ChildOutputObservation;
type UntrackedReader<'a> = &'a mut dyn FnMut(&Path, &str) -> Result<Vec<String>, FilePreviewError>;

const DIFF_BASE_ARGS: &[&str] = &[
    "diff",
    "--relative",
    "--no-ext-diff",
    "--no-textconv",
    "--no-color",
    "--unified=3",
    "--src-prefix=a/",
    "--dst-prefix=b/",
];

fn run_git_diff(root: &Path, extra: &[&str], run: GitRunner<'_>) -> ChildOutputObservation {
    let mut args = Vec::with_capacity(DIFF_BASE_ARGS.len() + extra.len() + 2);
    args.extend_from_slice(DIFF_BASE_ARGS);
    args.extend_from_slice(extra);
    // Scope the patch even if repository discovery changes after the probe.
    args.extend(["--", "."]);
    run(root, &args)
}

fn load_diff_with(
    root: &Path,
    mode: DiffMode,
    run: GitRunner<'_>,
    read_untracked: UntrackedReader<'_>,
) -> Result<DiffDocument, DiffViewerError> {
    let has_head = probe_head_commit(root, run)?;
    let (base_label, diff_observation) = match (mode, has_head) {
        (_, false) => ("index".to_owned(), run_git_diff(root, &["--cached"], run)),
        (DiffMode::WorkingTree, true) => ("HEAD".to_owned(), run_git_diff(root, &["HEAD"], run)),
        (DiffMode::VsBase, true) => {
            let base = resolve_integration_base(root, run)?;
            let obs = if base == "HEAD" {
                run_git_diff(root, &["HEAD"], run)
            } else {
                run_git_diff(root, &["--merge-base", base], run)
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
    // A staged deletion and its untracked replacement are separate patches.
    let tracked = files
        .iter()
        .filter(|file| file.status != DiffFileStatus::Deleted)
        .map(|file| file.path.clone())
        .collect::<BTreeSet<_>>();
    for path in untracked {
        if tracked.contains(&path) {
            continue;
        }
        if files.len() >= MAX_DIFF_FILES {
            truncated = true;
            break;
        }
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
                ChildOutputObservation::ExitFailure => Err(DiffViewerError::NotGitRepository),
                _ => Err(DiffViewerError::Unavailable),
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
    let stdout = match run(root, &["ls-files", "-z", "--others", "--exclude-standard"]) {
        ChildOutputObservation::Success { stdout, .. } => stdout,
        ChildOutputObservation::OutputTooLarge => return Err(DiffViewerError::TooLarge),
        _ => return Err(DiffViewerError::Unavailable),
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
        if let Some(raw_rest) = raw_line.strip_prefix("diff --git ") {
            if let Some(finished) = current.take() {
                files.push(finished);
            }
            if files.len() >= MAX_DIFF_FILES {
                truncated = true;
                break;
            }
            in_hunk = false;
            current = Some(DiffFile {
                path: extract_diff_path(raw_rest),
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
            if raw_line.starts_with("new file mode ") {
                file.status = DiffFileStatus::Added;
            } else if raw_line.starts_with("deleted file mode ") {
                file.status = DiffFileStatus::Deleted;
            } else if let Some(target) = raw_line.strip_prefix("rename to ") {
                file.status = DiffFileStatus::Renamed;
                file.path = sanitize_presentation_line(&decode_git_path(target));
            } else if let Some(target) = raw_line.strip_prefix("+++ ") {
                if let Some(path) = parse_plus_header_path(target) {
                    file.path = path;
                }
            } else if raw_line.starts_with("@@ ") {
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

fn parse_plus_header_path(raw_target: &str) -> Option<String> {
    let trimmed = raw_target.strip_suffix('\t').unwrap_or(raw_target);
    if trimmed == "/dev/null" {
        return None;
    }
    let decoded = decode_git_path(trimmed);
    let stripped = decoded.strip_prefix("b/").unwrap_or(&decoded);
    Some(sanitize_presentation_line(stripped))
}

fn extract_diff_path(raw_rest: &str) -> String {
    let candidate = if let Some((_, quoted_b)) = raw_rest.rsplit_once(" \"b/") {
        format!("\"b/{quoted_b}")
    } else if let Some((_, b_part)) = raw_rest.rsplit_once(" b/") {
        format!("b/{b_part}")
    } else {
        raw_rest.to_owned()
    };
    let decoded = decode_git_path(&candidate);
    let stripped = decoded.strip_prefix("b/").unwrap_or(&decoded);
    sanitize_presentation_line(stripped)
}

fn decode_git_path(raw: &str) -> String {
    let Some(inner) = raw.strip_prefix('"').and_then(|s| s.strip_suffix('"')) else {
        return raw.to_owned();
    };
    let bytes = inner.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            let next = bytes[i + 1];
            if (b'0'..=b'3').contains(&next)
                && i + 3 < bytes.len()
                && (b'0'..=b'7').contains(&bytes[i + 2])
                && (b'0'..=b'7').contains(&bytes[i + 3])
            {
                let value = (next - b'0') * 64 + (bytes[i + 2] - b'0') * 8 + (bytes[i + 3] - b'0');
                out.push(value);
                i += 4;
                continue;
            }
            let escaped = match next {
                b'\\' => b'\\',
                b'"' => b'"',
                b'n' => b'\n',
                b'r' => b'\r',
                b't' => b'\t',
                other => other,
            };
            out.push(escaped);
            i += 2;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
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
--- a/removed.rs
+++ /dev/null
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
        assert_eq!(files[3].path, "removed.rs");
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

    #[test]
    fn parse_unified_diff_decodes_quoted_non_ascii_spaces_and_neutralizes_escapes() {
        let sample = "\
diff --git \"a/\\346\\227\\245\\346\\234\\254\\350\\252\\236.txt\" \"b/\\346\\227\\245\\346\\234\\254\\350\\252\\236.txt\"
+++ \"b/\\346\\227\\245\\346\\234\\254\\350\\252\\236.txt\"
@@ -0,0 +1,1 @@
+\x1b[31mred\x1b]0;title\x07\u{202e}bidi
diff --git a/dir b/file.txt b/dir b/file.txt
+++ b/dir b/file.txt\t
@@ -0,0 +1,1 @@
+spaced
diff --git \"a/esc.txt\" \"b/dir\\\\quote\\\"\\n\\r\\t\\x.txt\"
";
        let (files, truncated) = parse_unified_diff(sample);
        assert!(!truncated);
        assert_eq!(files.len(), 3);
        assert_eq!(files[0].path, "日本語.txt");
        assert!(!files[0].lines[3].text.contains('\x1b'));
        assert!(!files[0].lines[3].text.contains('\x07'));
        assert!(!files[0].lines[3].text.contains('\u{202e}'));
        assert_eq!(files[1].path, "dir b/file.txt");
        assert!(files[2].path.starts_with("dir\\quote\""));
        assert!(files[2].path.ends_with("x.txt"));
        assert!(!files[2].path.contains('\n'));
        assert!(!files[2].path.contains('\r'));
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

        // Probe timeout returns Unavailable (both rev-parse and symbolic-ref).
        let mut timed_out = |_: &Path, _: &[&str]| ChildOutputObservation::TimedOut;
        assert_eq!(
            load_diff_with(root, DiffMode::WorkingTree, &mut timed_out, &mut reader),
            Err(DiffViewerError::Unavailable)
        );
        let mut symref_timeout = |_: &Path, args: &[&str]| match args {
            ["rev-parse", ..] => ChildOutputObservation::ExitFailure,
            _ => ChildOutputObservation::TimedOut,
        };
        assert_eq!(
            load_diff_with(
                root,
                DiffMode::WorkingTree,
                &mut symref_timeout,
                &mut reader
            ),
            Err(DiffViewerError::Unavailable)
        );

        // Orphan branch with cached diff + untracked binary, large, and unsafe paths.
        let mut orphan_git = |_: &Path, args: &[&str]| {
            match args {
            ["symbolic-ref", ..] => ok_stdout("refs/heads/main\n"),
            ["diff", ..] => ok_stdout(
                "diff --git a/staged.rs b/staged.rs\nnew file mode 100644\n@@ -0,0 +1,1 @@\n+hi\n",
            ),
            ["ls-files", ..] => ChildOutputObservation::Success {
                stdout: b"staged.rs\0../outside\0/abs\0\xffinvalid\0bad\x1bpath\0empty.txt\0bin.dat\0long.txt\0ok.txt\0ok.txt\0"
                    .to_vec(),
                stderr: Vec::new(),
            },
            _ => ChildOutputObservation::ExitFailure,
        }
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

        let mut ls_too_large = |_: &Path, args: &[&str]| match args {
            ["rev-parse", ..] => ok_stdout("abc\n"),
            ["diff", ..] => ok_stdout(""),
            _ => ChildOutputObservation::OutputTooLarge,
        };
        assert_eq!(
            load_diff_with(root, DiffMode::WorkingTree, &mut ls_too_large, &mut reader),
            Err(DiffViewerError::TooLarge)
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
    fn diff_refuses_non_worktrees_and_unavailable_probes() {
        for result in [ok_stdout("false\n\n"), ChildOutputObservation::ExitFailure] {
            assert_eq!(
                check_diff_root(result),
                Err(DiffViewerError::NotGitRepository)
            );
        }
        assert_eq!(
            check_diff_root(ChildOutputObservation::TimedOut),
            Err(DiffViewerError::Unavailable)
        );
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
        // Verify repo config overrides cannot break path parsing.
        git(&["config", "diff.noprefix", "true"]);
        git(&["config", "core.quotePath", "true"]);
        fs::write(root.join("tracked.txt"), "one\ntwo\n").unwrap();
        fs::write(root.join("日本語 file.txt"), "初回\n").unwrap();
        git(&["add", "tracked.txt", "日本語 file.txt"]);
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

        // Add working tree edits (including non-ASCII + space filename) + untracked file.
        fs::write(root.join("tracked.txt"), "one\nchanged\nworking\n").unwrap();
        fs::write(root.join("日本語 file.txt"), "初回\n変更\n").unwrap();
        fs::write(root.join("notes.txt"), "fresh line\n").unwrap();
        let nested = root.join("project");
        fs::create_dir(&nested).unwrap();
        for mode in [DiffMode::WorkingTree, DiffMode::VsBase] {
            assert_eq!(
                load_diff(&nested, mode),
                Err(DiffViewerError::NotGitRepository)
            );
        }
        let dirty_wt = load_diff(root, DiffMode::WorkingTree).unwrap();
        assert_eq!(dirty_wt.files.len(), 3);
        let paths = dirty_wt
            .files
            .iter()
            .map(|f| f.path.as_str())
            .collect::<Vec<_>>();
        assert!(paths.contains(&"tracked.txt"));
        assert!(paths.contains(&"日本語 file.txt"));
        assert!(paths.contains(&"notes.txt"));
        assert_eq!(dirty_wt.files[2].status, DiffFileStatus::Untracked);

        // Remove the index entry while leaving the edited file in the worktree.
        git(&["rm", "--cached", "tracked.txt"]);
        for mode in [DiffMode::WorkingTree, DiffMode::VsBase] {
            let doc = load_diff(root, mode).unwrap();
            let same_path = doc
                .files
                .iter()
                .filter(|file| file.path == "tracked.txt")
                .collect::<Vec<_>>();
            assert_eq!(same_path.len(), 2);
            assert_eq!(same_path[0].status, DiffFileStatus::Deleted);
            assert!(same_path[0].lines.iter().any(|line| line.text == "-one"));
            assert_eq!(same_path[1].status, DiffFileStatus::Untracked);
            assert!(
                same_path[1]
                    .lines
                    .iter()
                    .any(|line| line.text == "+working")
            );
        }
    }
}
