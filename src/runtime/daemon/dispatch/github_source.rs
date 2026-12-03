//! GitHub PR / Issue resolution and memo seeding for `SessionAction::Create`.
//!
//! Runs bounded `gh` and confined `git fetch` commands without a shell, keeps
//! PR refs under `refs/remotes/origin/pr/<number>` so they pass the standard
//! `session_base_ref` validation unchanged, and seeds the session scratchpad
//! only when it is still empty.

use std::path::Path;
use std::process::Command;
use std::time::Duration;

use chrono::Utc;
use serde::Deserialize;
use serde_json::Value;
use usagi_core::domain::github_source::{
    GitHubSourceKind, GitHubSourceMetadata, GitHubSourceRef, build_initial_memo,
    derive_session_name,
};
use usagi_core::domain::id::SessionId;
use usagi_core::domain::note::Scratchpad;
use usagi_core::infrastructure::bounded_process::{
    ChildOutputObservation, ChildPolicy, observe_command_output,
};
use usagi_core::infrastructure::git::confined_git_command;
use usagi_core::infrastructure::git::workspace_repositories::{
    RepositoryResolution, resolve_repository,
};
use usagi_core::infrastructure::store::state::WorkspaceStateStore;
use usagi_core::usecase::note;
use usagi_daemon::usecase::session_runtime::SessionRuntimeError;

const GH_VIEW_POLICY: ChildPolicy = ChildPolicy {
    timeout: Duration::from_secs(10),
    terminate_grace: Duration::from_secs(2),
    output_limit: 262_144, // 256 KiB
};

const GIT_FETCH_POLICY: ChildPolicy = ChildPolicy {
    timeout: Duration::from_secs(30),
    terminate_grace: Duration::from_secs(2),
    output_limit: 65_536, // 64 KiB
};

type ProcessRunner<'a> = &'a mut dyn FnMut(&Path, &[&str]) -> ChildOutputObservation;

/// Validated `name` / `pr` / `issue` combination parsed from a `Create` payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum CreateSourceRequest {
    Named(String),
    FromGitHub {
        explicit_name: Option<String>,
        source: GitHubSourceRef,
    },
}

/// Resolved GitHub metadata and optional fetched remote-tracking ref for PRs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ResolvedGitHubSource {
    pub(super) default_name: String,
    pub(super) fetched_base_ref: Option<String>,
    pub(super) initial_memo: String,
    pub(super) metadata: GitHubSourceMetadata,
}

fn optional_name_field(payload: &Value) -> Result<Option<String>, SessionRuntimeError> {
    match payload.get("name") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) if value.is_empty() => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.clone())),
        Some(_) => Err(SessionRuntimeError::InvalidRequest),
    }
}

fn optional_source_field(
    payload: &Value,
    key: &str,
) -> Result<Option<String>, SessionRuntimeError> {
    match payload.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => {
            let trimmed = value.trim();
            if trimmed.is_empty() {
                Ok(None)
            } else {
                Ok(Some(trimmed.to_owned()))
            }
        }
        Some(_) => Err(SessionRuntimeError::InvalidRequest),
    }
}

/// Extract and validate `name`, `pr`, and `issue` from a `SessionAction::Create`
/// request payload.
pub(super) fn extract_create_source_request(
    payload: &Value,
) -> Result<CreateSourceRequest, SessionRuntimeError> {
    let explicit_name = optional_name_field(payload)?;
    let pr = optional_source_field(payload, "pr")?;
    let issue = optional_source_field(payload, "issue")?;
    let has_base_ref = payload
        .get("base_ref")
        .is_some_and(|value| !value.is_null());

    if pr.is_some() && has_base_ref {
        return Err(SessionRuntimeError::InvalidRequest);
    }

    match (pr, issue) {
        (Some(_), Some(_)) => Err(SessionRuntimeError::InvalidRequest),
        (Some(raw), None) => Ok(CreateSourceRequest::FromGitHub {
            explicit_name,
            source: GitHubSourceRef::parse(GitHubSourceKind::PullRequest, &raw)
                .map_err(|_| SessionRuntimeError::InvalidRequest)?,
        }),
        (None, Some(raw)) => Ok(CreateSourceRequest::FromGitHub {
            explicit_name,
            source: GitHubSourceRef::parse(GitHubSourceKind::Issue, &raw)
                .map_err(|_| SessionRuntimeError::InvalidRequest)?,
        }),
        (None, None) => explicit_name
            .map(CreateSourceRequest::Named)
            .ok_or(SessionRuntimeError::InvalidRequest),
    }
}

/// Resolve a GitHub PR or Issue against the live `gh` CLI and confined `git`.
pub(super) fn resolve_github_source(
    workspace_root: &Path,
    source: &GitHubSourceRef,
) -> Result<ResolvedGitHubSource, SessionRuntimeError> {
    let single_repo = matches!(
        resolve_repository(&super::SystemGit, workspace_root),
        Ok(RepositoryResolution::TopLevel)
    );
    let mut gh = run_gh_cli;
    let mut git = run_git_fetch;
    resolve_github_source_with(workspace_root, source, single_repo, &mut gh, &mut git)
}

fn run_gh_cli(root: &Path, args: &[&str]) -> ChildOutputObservation {
    let mut command = Command::new("gh");
    command.current_dir(root);
    command.env("GH_PROMPT_DISABLED", "1");
    command.args(args);
    observe_command_output(command, GH_VIEW_POLICY)
}

fn run_git_fetch(root: &Path, args: &[&str]) -> ChildOutputObservation {
    let mut command = confined_git_command(root);
    command.args(args);
    observe_command_output(command, GIT_FETCH_POLICY)
}

fn resolve_github_source_with(
    workspace_root: &Path,
    source: &GitHubSourceRef,
    single_repo: bool,
    run_gh: ProcessRunner<'_>,
    run_git: ProcessRunner<'_>,
) -> Result<ResolvedGitHubSource, SessionRuntimeError> {
    if source.kind == GitHubSourceKind::PullRequest && !single_repo {
        return Err(SessionRuntimeError::DurableFailure(
            "PR-seeded sessions require a single Git repository workspace".to_owned(),
        ));
    }

    let gh_arg = source.gh_argument();
    let gh_observation = match source.kind {
        GitHubSourceKind::PullRequest => run_gh(
            workspace_root,
            &[
                "pr",
                "view",
                &gh_arg,
                "--json",
                "number,title,url,body,headRefName,baseRefName,author",
            ],
        ),
        GitHubSourceKind::Issue => run_gh(
            workspace_root,
            &[
                "issue",
                "view",
                &gh_arg,
                "--json",
                "number,title,url,body,author",
            ],
        ),
    };

    let stdout = match gh_observation {
        ChildOutputObservation::Success { stdout, .. } => stdout,
        ChildOutputObservation::TimedOut => {
            return Err(SessionRuntimeError::DurableFailure(
                "timed out while fetching GitHub PR/Issue metadata via gh".to_owned(),
            ));
        }
        ChildOutputObservation::OutputTooLarge => {
            return Err(SessionRuntimeError::DurableFailure(
                "GitHub PR/Issue metadata exceeded the safe response limit".to_owned(),
            ));
        }
        _ => {
            return Err(SessionRuntimeError::DurableFailure(format!(
                "could not fetch GitHub {} #{} via gh",
                source.kind.as_str(),
                source.number
            )));
        }
    };

    let metadata = parse_gh_metadata_json(source.kind, &stdout)?;
    let fetched_base_ref = if source.kind == GitHubSourceKind::PullRequest {
        let local_ref = format!("refs/remotes/origin/pr/{}", metadata.number);
        let refspec = format!("+refs/pull/{}/head:{local_ref}", metadata.number);
        match run_git(workspace_root, &["fetch", "--no-tags", "origin", &refspec]) {
            ChildOutputObservation::Success { .. } => Some(local_ref),
            ChildOutputObservation::TimedOut => {
                return Err(SessionRuntimeError::DurableFailure(format!(
                    "timed out fetching PR #{} from origin",
                    metadata.number
                )));
            }
            _ => {
                return Err(SessionRuntimeError::DurableFailure(format!(
                    "failed to fetch PR #{} head commit from origin",
                    metadata.number
                )));
            }
        }
    } else {
        None
    };

    let default_name = derive_session_name(metadata.kind, metadata.number, &metadata.title);
    let initial_memo = build_initial_memo(&metadata);
    Ok(ResolvedGitHubSource {
        default_name,
        fetched_base_ref,
        initial_memo,
        metadata,
    })
}

#[derive(Deserialize)]
struct GhAuthor {
    login: Option<String>,
}

#[derive(Deserialize)]
struct GhItemPayload {
    number: u64,
    title: String,
    #[serde(default)]
    url: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    author: Option<GhAuthor>,
    #[serde(default, rename = "headRefName")]
    head_ref_name: Option<String>,
    #[serde(default, rename = "baseRefName")]
    base_ref_name: Option<String>,
}

fn parse_gh_metadata_json(
    kind: GitHubSourceKind,
    raw: &[u8],
) -> Result<GitHubSourceMetadata, SessionRuntimeError> {
    let parsed: GhItemPayload = serde_json::from_slice(raw).map_err(|_| {
        SessionRuntimeError::DurableFailure("gh returned invalid PR/Issue JSON".to_owned())
    })?;
    if parsed.number == 0 || parsed.title.trim().is_empty() {
        return Err(SessionRuntimeError::DurableFailure(
            "gh returned incomplete PR/Issue metadata".to_owned(),
        ));
    }
    Ok(GitHubSourceMetadata {
        kind,
        number: parsed.number,
        title: parsed.title,
        url: parsed.url,
        body: parsed.body,
        author: parsed.author.and_then(|author| author.login),
        head_ref: parsed.head_ref_name,
        base_ref: parsed.base_ref_name,
    })
}

/// Seed the initial session scratchpad memo when the session does not yet have
/// a user-authored note.
pub(super) fn seed_session_memo(
    workspace_root: &Path,
    session_id: SessionId,
    session_name: &str,
    memo: &str,
) {
    let store = WorkspaceStateStore::new(workspace_root);
    let _ = note::initialize_session(&store, session_id, session_name, &Scratchpad::default());
    let target = note::Target::Managed(session_id);
    if let Ok(existing) = note::read(&store, target)
        && existing
            .note
            .as_deref()
            .is_none_or(|text| text.trim().is_empty())
    {
        let _ = note::set_note(&store, target, memo, Utc::now());
    }
}

/// Machine-readable summary attached to the `SessionAction::Create` reply body
/// when a session was created from a PR or Issue.
pub(super) fn source_summary_json(metadata: &GitHubSourceMetadata) -> Value {
    serde_json::json!({
        "kind": metadata.kind.as_str(),
        "number": metadata.number,
        "title": metadata.title,
        "url": metadata.url,
    })
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::process::Command;

    use serde_json::json;

    use super::*;

    fn ok_stdout(text: &str) -> ChildOutputObservation {
        ChildOutputObservation::Success {
            stdout: text.as_bytes().to_vec(),
            stderr: Vec::new(),
        }
    }

    #[test]
    fn extract_create_source_request_validates_combinations() {
        assert_eq!(
            extract_create_source_request(&json!({"name": "alpha"})).unwrap(),
            CreateSourceRequest::Named("alpha".into())
        );

        assert_eq!(
            extract_create_source_request(&json!({"pr": "#42"})).unwrap(),
            CreateSourceRequest::FromGitHub {
                explicit_name: None,
                source: GitHubSourceRef {
                    kind: GitHubSourceKind::PullRequest,
                    number: 42,
                    repository: None,
                },
            }
        );

        assert_eq!(
            extract_create_source_request(
                &json!({"name": "custom", "issue": "https://github.com/o/r/issues/7", "base_ref": "refs/heads/main"}),
            )
            .unwrap(),
            CreateSourceRequest::FromGitHub {
                explicit_name: Some("custom".into()),
                source: GitHubSourceRef {
                    kind: GitHubSourceKind::Issue,
                    number: 7,
                    repository: Some("o/r".into()),
                },
            }
        );

        assert_eq!(
            extract_create_source_request(&json!({"name": "", "pr": "12", "issue": "   "}))
                .unwrap(),
            CreateSourceRequest::FromGitHub {
                explicit_name: None,
                source: GitHubSourceRef {
                    kind: GitHubSourceKind::PullRequest,
                    number: 12,
                    repository: None,
                },
            }
        );

        // Non-empty whitespace around name is preserved verbatim so strict session
        // name validation still rejects it downstream.
        assert_eq!(
            extract_create_source_request(&json!({"name": " alpha "})).unwrap(),
            CreateSourceRequest::Named(" alpha ".into())
        );

        for invalid in [
            json!({}),
            json!({"name": ""}),
            json!({"name": 123}),
            json!({"pr": 42}),
            json!({"issue": true}),
            json!({"pr": "1", "issue": "2"}),
            json!({"pr": "1", "base_ref": "refs/heads/main"}),
            json!({"pr": "bad"}),
            json!({"issue": "https://github.com/o/r/pull/1"}),
        ] {
            assert_eq!(
                extract_create_source_request(&invalid),
                Err(SessionRuntimeError::InvalidRequest),
                "expected InvalidRequest for {invalid}"
            );
        }
    }

    #[test]
    fn resolve_github_source_with_fetches_pr_and_parses_issue() {
        let root = Path::new("/repo");
        let pr_ref = GitHubSourceRef::parse(GitHubSourceKind::PullRequest, "42").unwrap();
        let issue_ref = GitHubSourceRef::parse(GitHubSourceKind::Issue, "9").unwrap();

        let mut ok_gh = |_: &Path, args: &[&str]| {
            if args[0] == "pr" {
                ok_stdout(
                    r#"{"number":42,"title":"Fix diff modal","url":"https://github.com/kkyosuke/usagi/pull/42","body":"Details here","headRefName":"feat/diff","baseRefName":"main","author":{"login":"kkyosuke"}}"#,
                )
            } else {
                ok_stdout(
                    r#"{"number":9,"title":"Track crash","url":"https://github.com/kkyosuke/usagi/issues/9","body":"Steps","author":{"login":"alice"}}"#,
                )
            }
        };
        let mut ok_git = |_: &Path, args: &[&str]| {
            assert_eq!(
                args,
                [
                    "fetch",
                    "--no-tags",
                    "origin",
                    "+refs/pull/42/head:refs/remotes/origin/pr/42"
                ]
            );
            ok_stdout("")
        };

        let resolved_pr =
            resolve_github_source_with(root, &pr_ref, true, &mut ok_gh, &mut ok_git).unwrap();
        assert_eq!(resolved_pr.default_name, "pr-42-fix-diff-modal");
        assert_eq!(
            resolved_pr.fetched_base_ref.as_deref(),
            Some("refs/remotes/origin/pr/42")
        );
        assert!(
            resolved_pr
                .initial_memo
                .contains("# PR #42: Fix diff modal")
        );
        assert!(
            resolved_pr
                .initial_memo
                .contains("Branch: feat/diff -> main")
        );
        let summary = source_summary_json(&resolved_pr.metadata);
        assert_eq!(summary["kind"], "pr");
        assert_eq!(summary["number"], 42);

        let resolved_issue =
            resolve_github_source_with(root, &issue_ref, false, &mut ok_gh, &mut ok_git).unwrap();
        assert_eq!(resolved_issue.default_name, "issue-9-track-crash");
        assert_eq!(resolved_issue.fetched_base_ref, None);
        assert!(
            resolved_issue
                .initial_memo
                .contains("# Issue #9: Track crash")
        );

        // Multi-repo workspace refuses PR fetch cleanly before calling gh.
        assert!(matches!(
            resolve_github_source_with(root, &pr_ref, false, &mut ok_gh, &mut ok_git),
            Err(SessionRuntimeError::DurableFailure(_))
        ));

        // gh / git / JSON error modes return clear DurableFailure errors.
        let mut gh_timeout = |_: &Path, _: &[&str]| ChildOutputObservation::TimedOut;
        assert!(matches!(
            resolve_github_source_with(root, &issue_ref, true, &mut gh_timeout, &mut ok_git),
            Err(SessionRuntimeError::DurableFailure(msg)) if msg.contains("timed out")
        ));
        let mut gh_large = |_: &Path, _: &[&str]| ChildOutputObservation::OutputTooLarge;
        assert!(matches!(
            resolve_github_source_with(root, &issue_ref, true, &mut gh_large, &mut ok_git),
            Err(SessionRuntimeError::DurableFailure(msg)) if msg.contains("limit")
        ));
        let mut gh_fail = |_: &Path, _: &[&str]| ChildOutputObservation::ExitFailure;
        assert!(matches!(
            resolve_github_source_with(root, &issue_ref, true, &mut gh_fail, &mut ok_git),
            Err(SessionRuntimeError::DurableFailure(msg)) if msg.contains("issue #9")
        ));
        let mut bad_json = |_: &Path, _: &[&str]| ok_stdout("{not-json");
        assert!(matches!(
            resolve_github_source_with(root, &issue_ref, true, &mut bad_json, &mut ok_git),
            Err(SessionRuntimeError::DurableFailure(msg)) if msg.contains("invalid")
        ));
        let mut empty_title = |_: &Path, _: &[&str]| ok_stdout(r#"{"number":9,"title":"  "}"#);
        assert!(matches!(
            resolve_github_source_with(root, &issue_ref, true, &mut empty_title, &mut ok_git),
            Err(SessionRuntimeError::DurableFailure(msg)) if msg.contains("incomplete")
        ));
        let mut git_timeout = |_: &Path, _: &[&str]| ChildOutputObservation::TimedOut;
        assert!(matches!(
            resolve_github_source_with(root, &pr_ref, true, &mut ok_gh, &mut git_timeout),
            Err(SessionRuntimeError::DurableFailure(msg)) if msg.contains("timed out")
        ));
        let mut git_fail = |_: &Path, _: &[&str]| ChildOutputObservation::ExitFailure;
        assert!(matches!(
            resolve_github_source_with(root, &pr_ref, true, &mut ok_gh, &mut git_fail),
            Err(SessionRuntimeError::DurableFailure(msg)) if msg.contains("failed to fetch")
        ));
    }

    #[test]
    fn seed_session_memo_writes_once_and_preserves_existing_user_note() {
        let dir = tempfile::tempdir().unwrap();
        let id = SessionId::new();
        seed_session_memo(dir.path(), id, "pr-1-fix", "# PR #1: Fix");
        let store = WorkspaceStateStore::new(dir.path());
        assert_eq!(
            note::read(&store, note::Target::Managed(id))
                .unwrap()
                .note
                .as_deref(),
            Some("# PR #1: Fix")
        );
        // Existing note is preserved on idempotent re-seed.
        seed_session_memo(dir.path(), id, "pr-1-fix", "overwrite attempt");
        assert_eq!(
            note::read(&store, note::Target::Managed(id))
                .unwrap()
                .note
                .as_deref(),
            Some("# PR #1: Fix")
        );
    }

    #[test]
    fn run_git_fetch_fetches_pr_ref_from_local_bare_origin_and_non_repo_refuses_pr() {
        let tmp = tempfile::tempdir().unwrap();
        let origin = tmp.path().join("origin.git");
        let work = tmp.path().join("work");
        let git = |cwd: &Path, args: &[&str]| {
            let status = Command::new("git")
                .current_dir(cwd)
                .args(args)
                .status()
                .expect("git");
            assert!(status.success(), "git {args:?} failed");
        };
        git(tmp.path(), &["init", "--bare", origin.to_str().unwrap()]);
        git(
            tmp.path(),
            &["clone", origin.to_str().unwrap(), work.to_str().unwrap()],
        );
        git(&work, &["config", "user.name", "Test"]);
        git(&work, &["config", "user.email", "test@example.com"]);
        fs::write(work.join("a.txt"), "hello\n").unwrap();
        git(&work, &["add", "a.txt"]);
        git(&work, &["commit", "-m", "init"]);
        git(&work, &["push", "origin", "HEAD:refs/pull/55/head"]);

        let obs = run_git_fetch(
            &work,
            &[
                "fetch",
                "--no-tags",
                "origin",
                "+refs/pull/55/head:refs/remotes/origin/pr/55",
            ],
        );
        assert!(matches!(obs, ChildOutputObservation::Success { .. }));

        // Non-git directory triggers the single_repo == false refusal via resolve_github_source,
        // and invoking run_gh_cli directly exercises the bounded command wrapper safely.
        let plain_dir = tempfile::tempdir().unwrap();
        let _ = run_gh_cli(plain_dir.path(), &["--version"]);
        let pr_ref = GitHubSourceRef::parse(GitHubSourceKind::PullRequest, "55").unwrap();
        assert!(matches!(
            resolve_github_source(plain_dir.path(), &pr_ref),
            Err(SessionRuntimeError::DurableFailure(msg)) if msg.contains("single Git repository")
        ));
    }
}
