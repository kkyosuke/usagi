//! On-demand change summary for a caller-filtered lifecycle snapshot.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use usagi_core::domain::presentation_text::presentation_text_is_safe;
use usagi_core::domain::session_lifecycle::{AgentPhase, SessionLifecycle, validate_session_name};
use usagi_core::domain::workspace_layout::{SESSIONS_DIR, STATE_DIR};
use usagi_core::infrastructure::bounded_process::{
    ChildOutputObservation, ChildPolicy, observe_command_output,
};
use usagi_core::infrastructure::git::{
    confined_git_command, is_linked_worktree, workspace_repositories,
};
use usagi_core::infrastructure::ipc::SessionAction;
use usagi_core::infrastructure::session_snapshot::{
    SessionListSnapshot, SessionOverview, SessionOverviewRow,
};
use usagi_daemon::usecase::session_runtime::SessionRuntimeError;

// Leave room in the CLI's 10 s request for IPC, and in the 1 MiB response for
// the session rows and escaping. Never publish a partial count for one row.
const SCAN_TIMEOUT: Duration = Duration::from_secs(6);
const PATH_BUDGET: usize = 256 * 1024;

pub(super) fn reply(
    action: SessionAction,
    payload: &serde_json::Value,
    root: &Path,
    snapshot: &SessionListSnapshot,
    revision: impl FnOnce() -> Result<u64, SessionRuntimeError>,
) -> Result<serde_json::Value, SessionRuntimeError> {
    if action != SessionAction::Overview || payload["change_summary"] != true {
        return serde_json::to_value(snapshot).or(Err(SessionRuntimeError::Storage));
    }
    // No runtime lock spans Git IO. Never attribute a replacement worktree's
    // changes to an older incarnation that happened to use the same name.
    let overview = observe(root, snapshot);
    if revision()? != snapshot.revision {
        return Err(SessionRuntimeError::ScopeUnavailable);
    }
    serde_json::to_value(overview).or(Err(SessionRuntimeError::Storage))
}

fn observe(root: &Path, snapshot: &SessionListSnapshot) -> SessionOverview {
    let deadline = Instant::now() + SCAN_TIMEOUT;
    let bases = std::cell::OnceCell::new();
    let mut remaining = PATH_BUDGET;
    let mut overlaps: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut sessions = Vec::new();
    for item in &snapshot.sessions {
        let session = &item.session;
        let name = &session.name;
        let mut row = SessionOverviewRow {
            name: name.clone(),
            lifecycle: session.lifecycle,
            agent_phase: item
                .runtime
                .as_ref()
                .map_or(AgentPhase::Absent, |runtime| runtime.agent_phase),
            changed_files: None,
        };
        if session.lifecycle == SessionLifecycle::Available
            && validate_session_name(name).is_ok()
            && let Some(repos) = bases.get_or_init(|| repositories(root, deadline))
            && let Some(paths) = changes(root, repos, name, deadline, remaining)
        {
            row.changed_files = Some(paths.len());
            for path in paths {
                remaining -= path_cost(&path, name);
                overlaps.entry(path).or_default().push(name.clone());
            }
        }
        sessions.push(row);
    }
    overlaps.retain(|_, owners| {
        owners.sort();
        owners.len() > 1
    });
    SessionOverview {
        workspace_id: snapshot.workspace_id,
        revision: snapshot.revision,
        sessions,
        overlaps,
    }
}

fn path_cost(path: &str, name: &str) -> usize {
    path.len() + name.len() + 16
}

struct Repository {
    relative: PathBuf,
    common_dir: String,
    head: String,
}

fn repositories(root: &Path, deadline: Instant) -> Option<Vec<Repository>> {
    let mut bases = Vec::new();
    for relative in workspace_repositories(root).ok()? {
        let (common_dir, head) = identity(&root.join(&relative), deadline)?;
        bases.push(Repository {
            relative,
            common_dir,
            head,
        });
    }
    Some(bases)
}

fn identity(repo: &Path, deadline: Instant) -> Option<(String, String)> {
    let output = git(
        repo,
        &[
            "rev-parse",
            "--is-inside-work-tree",
            "--show-prefix",
            "--path-format=absolute",
            "--git-common-dir",
            "HEAD",
        ],
        deadline,
    )?;
    let (common, head) = output
        .strip_prefix("true\n\n")?
        .strip_suffix('\n')?
        .rsplit_once('\n')?;
    Some((common.to_owned(), head.to_owned()))
}

fn changes(
    root: &Path,
    repos: &[Repository],
    name: &str,
    deadline: Instant,
    mut remaining: usize,
) -> Option<BTreeSet<String>> {
    let session = root.join(STATE_DIR).join(SESSIONS_DIR).join(name);
    let mut paths = BTreeSet::new();
    for base in repos {
        let repo = session.join(&base.relative);
        if repo.canonicalize().ok()? != repo
            || !is_linked_worktree(&repo)
            || identity(&repo, deadline)?.0 != base.common_dir
        {
            return None;
        }
        for args in [
            [
                "diff",
                "--relative",
                "--no-ext-diff",
                "--no-textconv",
                "--no-renames",
                "--name-only",
                "-z",
                "--merge-base",
                &base.head,
                "--",
                ".",
            ]
            .as_slice(),
            &[
                "ls-files",
                "-z",
                "--others",
                "--exclude-standard",
                "--",
                ".",
            ],
        ] {
            let output = git(&repo, args, deadline)?;
            for entry in output.split_terminator('\0') {
                let path = base
                    .relative
                    .join(entry)
                    .into_os_string()
                    .into_string()
                    .ok()?;
                if !presentation_text_is_safe(&path) {
                    return None;
                }
                remaining = remaining.checked_sub(path_cost(&path, name))?;
                paths.insert(path);
            }
        }
    }
    Some(paths)
}

fn git(repo: &Path, args: &[&str], deadline: Instant) -> Option<String> {
    let mut command = confined_git_command(repo);
    command
        .env("GIT_NO_LAZY_FETCH", "1")
        .arg("--no-optional-locks")
        .args(args);
    let policy = ChildPolicy {
        timeout: deadline
            .checked_duration_since(Instant::now())?
            .min(Duration::from_secs(1)),
        terminate_grace: Duration::from_millis(100),
        output_limit: PATH_BUDGET,
    };
    match observe_command_output(command, policy) {
        ChildOutputObservation::Success { stdout, .. } => String::from_utf8(stdout).ok(),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use usagi_core::domain::agent::ProviderResumeReason;
    use usagi_core::domain::id::{OperationId, WorkspaceId, WorktreeId};
    use usagi_core::domain::session_lifecycle::ManagedSession;
    use usagi_core::infrastructure::session_snapshot::{
        SessionListItem, SessionRuntimeObservation,
    };

    fn run(root: &Path, args: &[&str]) {
        let result = confined_git_command(root)
            .args([
                "-c",
                "user.name=test",
                "-c",
                "user.email=test@example.com",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(result.status.success(), "{args:?}: {result:?}");
    }

    fn repository(root: &Path) {
        fs::create_dir_all(root).unwrap();
        run(root, &["init", "-q"]);
        fs::write(root.join("tracked"), "base\n").unwrap();
        run(root, &["add", "tracked"]);
        run(root, &["commit", "-qm", "base"]);
    }

    fn checkout(root: &Path, name: &str, relative: &str) -> PathBuf {
        let dir = root
            .join(STATE_DIR)
            .join(SESSIONS_DIR)
            .join(name)
            .join(relative);
        run(
            &root.join(relative),
            &["worktree", "add", "-qb", name, dir.to_str().unwrap()],
        );
        dir
    }

    fn snapshot(names: &[&str]) -> SessionListSnapshot {
        let sessions = names
            .iter()
            .map(|name| {
                let mut session = ManagedSession::new_creating(
                    (*name).into(),
                    OperationId::new(),
                    chrono::Utc::now(),
                );
                session.lifecycle = SessionLifecycle::Available;
                let runtime = SessionRuntimeObservation {
                    creator_continuation: None,
                    director_continuation: None,
                    agent_phase: AgentPhase::Running,
                    agent_resumable: false,
                    agent_resume_reason: ProviderResumeReason::ProviderMetadataUnavailable,
                    agent_status: None,
                    parent_session_name: None,
                    organization_depth: 1,
                    organization_path: vec![],
                };
                SessionListItem {
                    session: session.into(),
                    role_summary: None,
                    runtime: Some(runtime).into(),
                }
            })
            .collect();
        SessionListSnapshot {
            workspace_id: WorkspaceId::new(),
            root_worktree_id: WorktreeId::new(),
            revision: 7,
            sessions,
            root_agent_phase: None,
        }
    }

    #[test]
    fn session_overview_is_opt_in_and_rejects_a_changed_revision() {
        let workspace = tempfile::tempdir().unwrap();
        let root = workspace.path();
        let source = snapshot(&[]);
        let enabled = serde_json::json!({"change_summary": true});
        let checks = std::cell::Cell::new(0);
        let revision = || {
            checks.set(checks.get() + 1);
            Ok(source.revision)
        };
        for (action, args) in [
            (SessionAction::Overview, serde_json::json!({})),
            (SessionAction::List, enabled.clone()),
        ] {
            let body = reply(action, &args, root, &source, revision).unwrap();
            assert_eq!(body, serde_json::json!(source));
            assert_eq!(checks.get(), 0);
        }
        let current = reply(SessionAction::Overview, &enabled, root, &source, revision).unwrap();
        assert_eq!(checks.get(), 1);
        assert_eq!(current["overlaps"], serde_json::json!({}));
        assert!(matches!(
            reply(SessionAction::Overview, &enabled, root, &source, || Ok(8)),
            Err(SessionRuntimeError::ScopeUnavailable)
        ));
    }

    #[test]
    fn session_overview_compares_commits_staged_unstaged_and_untracked_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        repository(&root);
        let a = checkout(&root, "alpha", "");
        let b = checkout(&root, "beta", "");
        checkout(&root, "clean", "");
        fs::write(a.join("tracked"), "committed").unwrap();
        run(&a, &["commit", "-qam", "change"]);
        fs::write(a.join("only-a"), "staged").unwrap();
        run(&a, &["add", "only-a"]);
        fs::write(b.join("tracked"), "unstaged").unwrap();
        for dir in [&a, &b] {
            fs::write(dir.join("新 ファイル"), "untracked").unwrap();
        }
        let mut source = snapshot(&["beta", "alpha", "clean", "missing", "failed"]);
        source.sessions[4].session.lifecycle = SessionLifecycle::Failed;
        let summary = observe(&root, &source);
        assert_eq!(summary.revision, 7);
        assert_eq!(summary.sessions[0].agent_phase, AgentPhase::Running);
        assert_eq!(summary.sessions[0].changed_files, Some(2));
        assert_eq!(summary.sessions[1].changed_files, Some(3));
        assert_eq!(summary.sessions[2].changed_files, Some(0));
        assert_eq!(summary.sessions[3].changed_files, None);
        assert_eq!(summary.sessions[4].changed_files, None);
        assert_eq!(summary.overlaps.len(), 2);
        assert_eq!(summary.overlaps["tracked"], ["alpha", "beta"]);
        assert_eq!(summary.overlaps["新 ファイル"], ["alpha", "beta"]);
        let only_a = observe(&root, &snapshot(&["alpha"]));
        assert!(only_a.overlaps.is_empty());
        assert!(!serde_json::to_string(&only_a).unwrap().contains("only-a"));
    }

    #[test]
    fn session_overview_qualifies_mirror_paths_and_rejects_foreign_worktrees() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        for relative in ["api", "web"] {
            repository(&root.join(relative));
            for name in ["a", "b"] {
                checkout(&root, name, relative);
            }
        }
        let sessions = root.join(STATE_DIR).join(SESSIONS_DIR);
        fs::write(sessions.join("a/api/tracked"), "api").unwrap();
        fs::write(sessions.join("b/web/tracked"), "web").unwrap();
        let source = snapshot(&["a", "b"]);
        assert!(observe(&root, &source).overlaps.is_empty());
        fs::write(sessions.join("b/api/tracked"), "api change").unwrap();
        assert_eq!(observe(&root, &source).overlaps["api/tracked"], ["a", "b"]);
        let other = sessions.join("foreign/api");
        run(
            &root.join("web"),
            &["worktree", "add", "--detach", other.to_str().unwrap()],
        );
        let deadline = Instant::now() + SCAN_TIMEOUT;
        let repos = repositories(&root, deadline).unwrap();
        assert!(changes(&root, &repos[..1], "foreign", deadline, PATH_BUDGET).is_none());
    }

    #[test]
    fn session_overview_rejects_partial_or_ambiguous_comparisons() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        assert_eq!(
            observe(&root, &snapshot(&[])).sessions,
            Vec::<SessionOverviewRow>::new()
        );
        assert_eq!(
            observe(&root, &snapshot(&["one"])).sessions[0].changed_files,
            None
        );
        repository(&root);
        let one = checkout(&root, "one", "");
        let deadline = Instant::now() + SCAN_TIMEOUT;
        let repos = repositories(&root, deadline).unwrap();
        assert!(
            identity(
                &root,
                Instant::now().checked_sub(Duration::from_secs(1)).unwrap()
            )
            .is_none()
        );
        fs::write(one.join("tracked"), "changed").unwrap();
        assert!(changes(&root, &repos, "one", deadline, 1).is_none());
        fs::write(one.join("unsafe\nname"), "control").unwrap();
        assert!(changes(&root, &repos, "one", deadline, PATH_BUDGET).is_none());
        assert_eq!(
            observe(&root, &snapshot(&["../one"])).sessions[0].changed_files,
            None
        );
    }
}
