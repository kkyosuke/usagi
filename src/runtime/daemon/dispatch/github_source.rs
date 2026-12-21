//! GitHub PR / Issue resolution and memo seeding for `SessionAction::Create`.
//!
//! Runs bounded, environment-confined `gh` and `git` commands without a shell,
//! verifies PR remote repository alignment before invoking `gh`, keeps PR refs
//! under `refs/remotes/origin/pr/<number>` so they pass the standard
//! `session_base_ref` validation unchanged, serializes retries through
//! `perform_create_with_prepare`, and atomically seeds the session scratchpad
//! only when the session has never had a note entry yet.

use std::path::Path;
use std::process::Command;
use std::sync::Mutex;
use std::time::Duration;

use chrono::Utc;
use serde::Deserialize;
use serde_json::Value;
use usagi_core::domain::github_source::{
    GitHubSourceKind, GitHubSourceMetadata, GitHubSourceRef, build_initial_memo,
    derive_session_name, parse_github_remote_repository,
};
use usagi_core::domain::id::{AgentContinuationRef, AgentId, SessionId};
use usagi_core::domain::note::Scratchpad;
use usagi_core::domain::presentation_text::sanitize_presentation_line;
use usagi_core::domain::session_lifecycle::validate_session_name;
use usagi_core::domain::workspace_state::WorkspaceState;
use usagi_core::infrastructure::bounded_process::{
    ChildOutputObservation, ChildPolicy, observe_command_output,
};
use usagi_core::infrastructure::git::workspace_repositories::{
    RepositoryResolution, resolve_repository,
};
use usagi_core::infrastructure::git::{GitRunner, confine_git_environment, confined_git_command};
use usagi_core::infrastructure::store::state::WorkspaceStateStore;
use usagi_core::usecase::ports::WorkspaceStateRepository;
use usagi_daemon::usecase::session_runtime::{
    SessionReply, SessionRuntime, SessionRuntimeError, perform_create_with_prepare,
};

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

/// Caller lineage metadata attached to `SessionAction::Create`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct CreateCallerContext {
    pub(super) parent_session_id: Option<SessionId>,
    pub(super) creator_agent_id: Option<AgentId>,
    pub(super) creator_continuation: Option<AgentContinuationRef>,
}

impl CreateCallerContext {
    pub(super) fn from_authenticated(
        authenticated: Option<&usagi_daemon::usecase::agent_ipc::AuthenticatedDispatchCaller>,
    ) -> Self {
        match authenticated {
            Some(authenticated) => Self {
                parent_session_id: authenticated.caller.session_id,
                creator_agent_id: Some(authenticated.caller.agent_id),
                creator_continuation: authenticated.continuation,
            },
            None => Self::default(),
        }
    }
}

/// Request inputs for a GitHub-seeded `SessionAction::Create`.
pub(super) struct GitHubCreateRequest<'a> {
    pub(super) operation_id: &'a str,
    pub(super) payload: &'a Value,
    pub(super) explicit_name: Option<String>,
    pub(super) source: &'a GitHubSourceRef,
    pub(super) caller: CreateCallerContext,
}

/// Read-only GitHub metadata resolved before any mutating `git fetch`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct LookedUpGitHubSource {
    pub(super) default_name: String,
    pub(super) initial_memo: String,
    pub(super) metadata: GitHubSourceMetadata,
    /// Cross-repository (fork) PRs carry untrusted code, so unsandboxed
    /// workspace `setup_commands` are skipped automatically.
    pub(super) skip_setup_commands: bool,
}

/// Outcome of a GitHub-seeded `SessionAction::Create` (fresh or replayed).
pub(super) struct GitHubCreateOutcome {
    pub(super) reply: SessionReply,
    pub(super) effective_name: Option<String>,
    pub(super) resolved: Option<LookedUpGitHubSource>,
}

fn optional_name_field(payload: &Value) -> Result<Option<String>, SessionRuntimeError> {
    match payload.get("name") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => {
            let trimmed = value.trim();
            if trimmed.is_empty() {
                Ok(None)
            } else {
                validate_session_name(trimmed).map_err(|_| SessionRuntimeError::InvalidRequest)?;
                Ok(Some(trimmed.to_owned()))
            }
        }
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
/// request payload before any GitHub/Git side effects occur.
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

/// Stable idempotency key derived only from immutable create inputs so retries
/// replay cleanly even if the GitHub PR/Issue title changes between attempts.
pub(super) fn github_source_replay_key(
    payload: &Value,
    explicit_name: Option<&str>,
    source: &GitHubSourceRef,
    caller: CreateCallerContext,
) -> String {
    let base_ref = payload
        .get("base_ref")
        .and_then(Value::as_str)
        .map_or("", str::trim);
    let role = payload
        .get("role")
        .and_then(Value::as_str)
        .map_or("", str::trim);
    let parent = caller
        .parent_session_id
        .map_or_else(String::new, |id| id.to_string());
    let agent = caller
        .creator_agent_id
        .map_or_else(String::new, |id| id.to_string());
    let continuation = caller
        .creator_continuation
        .map_or_else(String::new, |id| id.to_string());
    format!(
        "{}|{}|{}|{}|{}|{}|{}|{}",
        source.kind.as_str(),
        source.wire_value(),
        explicit_name.unwrap_or(""),
        base_ref,
        role,
        parent,
        agent,
        continuation,
    )
}

/// Populate standard create payload fields shared by named and GitHub-seeded creates.
pub(super) fn build_create_payload(
    original: &Value,
    effective_name: &str,
    fetched_base_ref: Option<&str>,
    caller: CreateCallerContext,
    github_source_key: Option<&str>,
) -> Value {
    let mut map = original.as_object().cloned().unwrap_or_default();
    map.insert("name".to_owned(), serde_json::json!(effective_name));
    if let Some(base_ref) = fetched_base_ref {
        map.insert("base_ref".to_owned(), serde_json::json!(base_ref));
    }
    if let Some(source_key) = github_source_key {
        map.insert(
            "github_source_key".to_owned(),
            serde_json::json!(source_key),
        );
    } else {
        map.remove("github_source_key");
    }
    map.remove("skip_setup_commands");
    map.insert(
        "parent_session_id".to_owned(),
        serde_json::json!(caller.parent_session_id),
    );
    map.insert(
        "creator_agent_id".to_owned(),
        serde_json::json!(caller.creator_agent_id),
    );
    map.insert(
        "creator_continuation".to_owned(),
        serde_json::json!(caller.creator_continuation),
    );
    Value::Object(map)
}

/// Restrict the `sessions` array in a `SessionAction::Create` reply so an
/// authenticated MCP caller can observe only the session it created (or no
/// sessions at all if a replayed create's session was later removed).
pub(super) fn scope_create_reply_for_caller(body: &mut Value, target_id: Option<SessionId>) {
    let Some(sessions) = body.get_mut("sessions").and_then(Value::as_array_mut) else {
        return;
    };
    match target_id {
        Some(id) => {
            let target = serde_json::json!(id);
            sessions.retain(|session| session.get("session_id") == Some(&target));
        }
        None => sessions.clear(),
    }
}

/// Execute a GitHub-seeded `SessionAction::Create` serialized under the
/// operation's `create_lock`:
/// 1. Replays any already-journaled operation before invoking `gh` / `git fetch`.
/// 2. Authorizes any explicit session name before calling `gh`.
/// 3. Looks up read-only PR/Issue metadata via `gh` (after origin verification).
/// 4. Authorizes the derived session name before mutating `refs/remotes/origin/pr/<N>`.
/// 5. Fetches the PR head ref (for PRs only) and executes `perform_create`.
pub(super) fn perform_github_source_create(
    runtime: &Mutex<SessionRuntime>,
    git: &dyn GitRunner,
    workspace_root: &Path,
    request: GitHubCreateRequest<'_>,
    authorize: &dyn Fn(&str) -> Result<(), SessionRuntimeError>,
) -> Result<GitHubCreateOutcome, SessionRuntimeError> {
    let mut lookup = lookup_github_metadata;
    let mut fetch = fetch_pr_head_ref;
    perform_github_source_create_inner(
        runtime,
        git,
        workspace_root,
        request,
        false,
        authorize,
        &mut lookup,
        &mut fetch,
    )
}

pub(super) fn perform_github_source_delegated_create(
    runtime: &Mutex<SessionRuntime>,
    git: &dyn GitRunner,
    workspace_root: &Path,
    request: GitHubCreateRequest<'_>,
    authorize: &dyn Fn(&str) -> Result<(), SessionRuntimeError>,
) -> Result<GitHubCreateOutcome, SessionRuntimeError> {
    let mut lookup = lookup_github_metadata;
    let mut fetch = fetch_pr_head_ref;
    perform_github_source_create_inner(
        runtime,
        git,
        workspace_root,
        request,
        true,
        authorize,
        &mut lookup,
        &mut fetch,
    )
}

#[cfg(test)]
fn perform_github_source_create_with(
    runtime: &Mutex<SessionRuntime>,
    git: &dyn GitRunner,
    workspace_root: &Path,
    request: GitHubCreateRequest<'_>,
    authorize: &dyn Fn(&str) -> Result<(), SessionRuntimeError>,
    lookup: &mut dyn FnMut(
        &Path,
        &GitHubSourceRef,
    ) -> Result<LookedUpGitHubSource, SessionRuntimeError>,
    fetch: &mut dyn FnMut(&Path, u64) -> Result<String, SessionRuntimeError>,
) -> Result<GitHubCreateOutcome, SessionRuntimeError> {
    perform_github_source_create_inner(
        runtime,
        git,
        workspace_root,
        request,
        false,
        authorize,
        lookup,
        fetch,
    )
}

#[allow(clippy::too_many_arguments)] // Shared seam injects lookup/fetch runners and create origin for direct and delegated paths.
fn perform_github_source_create_inner(
    runtime: &Mutex<SessionRuntime>,
    git: &dyn GitRunner,
    workspace_root: &Path,
    request: GitHubCreateRequest<'_>,
    delegated: bool,
    authorize: &dyn Fn(&str) -> Result<(), SessionRuntimeError>,
    lookup: &mut dyn FnMut(
        &Path,
        &GitHubSourceRef,
    ) -> Result<LookedUpGitHubSource, SessionRuntimeError>,
    fetch: &mut dyn FnMut(&Path, u64) -> Result<String, SessionRuntimeError>,
) -> Result<GitHubCreateOutcome, SessionRuntimeError> {
    let GitHubCreateRequest {
        operation_id,
        payload,
        explicit_name,
        source,
        caller,
    } = request;
    let source_key = github_source_replay_key(payload, explicit_name.as_deref(), source, caller);
    let replay_scope = usagi_daemon::usecase::session_runtime::PreparedCreateReplayScope {
        expected_source_key: &source_key,
        explicit_name: explicit_name.as_deref(),
        parent_session_id: caller.parent_session_id,
        creator_agent_id: caller.creator_agent_id,
    };
    let prepare = || {
        if let Some(name) = explicit_name.as_deref() {
            authorize(name)?;
        }
        let looked_up = lookup(workspace_root, source)?;
        let effective_name = if let Some(name) = explicit_name.as_deref() {
            name.to_owned()
        } else {
            authorize(&looked_up.default_name)?;
            looked_up.default_name.clone()
        };
        let fetched_base_ref = if source.kind == GitHubSourceKind::PullRequest {
            Some(fetch(workspace_root, looked_up.metadata.number)?)
        } else {
            None
        };
        let mut create_payload = build_create_payload(
            payload,
            &effective_name,
            fetched_base_ref.as_deref(),
            caller,
            Some(&source_key),
        );
        if looked_up.skip_setup_commands
            && let Some(map) = create_payload.as_object_mut()
        {
            map.insert("skip_setup_commands".to_owned(), serde_json::json!(true));
        }
        Ok((create_payload, (effective_name, looked_up)))
    };
    let (reply, replayed_name, prepared) = if delegated {
        usagi_daemon::usecase::session_runtime::perform_delegated_create_with_prepare(
            runtime,
            git,
            operation_id,
            replay_scope,
            prepare,
        )?
    } else {
        perform_create_with_prepare(runtime, git, operation_id, replay_scope, prepare)?
    };
    match prepared {
        Some((effective_name, looked_up)) => Ok(GitHubCreateOutcome {
            reply,
            effective_name: Some(effective_name),
            resolved: Some(looked_up),
        }),
        None => Ok(GitHubCreateOutcome {
            reply,
            effective_name: replayed_name,
            resolved: None,
        }),
    }
}

/// Resolve read-only GitHub PR or Issue metadata via the confined `gh` CLI.
fn lookup_github_metadata(
    workspace_root: &Path,
    source: &GitHubSourceRef,
) -> Result<LookedUpGitHubSource, SessionRuntimeError> {
    let single_repo = matches!(
        resolve_repository(&super::SystemGit, workspace_root),
        Ok(RepositoryResolution::TopLevel)
    );
    let mut gh = run_gh_cli;
    let mut git = run_git_confined;
    lookup_github_metadata_with(workspace_root, source, single_repo, &mut gh, &mut git)
}

fn fetch_pr_head_ref(workspace_root: &Path, number: u64) -> Result<String, SessionRuntimeError> {
    let mut git = run_git_confined;
    fetch_pr_head_ref_with(workspace_root, number, &mut git)
}

fn build_gh_command(root: &Path, args: &[&str]) -> Command {
    let mut command = Command::new("gh");
    command.current_dir(root);
    confine_git_environment(&mut command);
    command.env_remove("GH_REPO");
    command.env_remove("GH_HOST");
    command.env_remove("GH_CONFIG_DIR");
    command.env_remove("GH_BROWSER");
    command.env_remove("BROWSER");
    command.env_remove("GH_ENTERPRISE_TOKEN");
    command.env_remove("GITHUB_ENTERPRISE_TOKEN");
    command.env("GH_PROMPT_DISABLED", "1");
    command.env("GH_PAGER", "");
    command.env("PAGER", "");
    command.args(args);
    command
}

fn run_gh_cli(root: &Path, args: &[&str]) -> ChildOutputObservation {
    observe_command_output(build_gh_command(root, args), GH_VIEW_POLICY)
}

fn run_git_confined(root: &Path, args: &[&str]) -> ChildOutputObservation {
    let mut command = confined_git_command(root);
    command.args(args);
    observe_command_output(command, GIT_FETCH_POLICY)
}

fn origin_github_repository(workspace_root: &Path, run_git: ProcessRunner<'_>) -> Option<String> {
    let ChildOutputObservation::Success { stdout, .. } =
        run_git(workspace_root, &["remote", "get-url", "origin"])
    else {
        return None;
    };
    parse_github_remote_repository(&String::from_utf8_lossy(&stdout))
}

fn verify_origin_matches(
    workspace_root: &Path,
    kind: GitHubSourceKind,
    target_repo: &str,
    run_git: ProcessRunner<'_>,
) -> Result<(), SessionRuntimeError> {
    let label = match kind {
        GitHubSourceKind::PullRequest => "PR",
        GitHubSourceKind::Issue => "Issue",
    };
    let ChildOutputObservation::Success { stdout, .. } =
        run_git(workspace_root, &["remote", "get-url", "origin"])
    else {
        return Err(SessionRuntimeError::DurableFailure(format!(
            "{label} URL requires an origin remote pointing to the same GitHub repository"
        )));
    };
    let origin_url = String::from_utf8_lossy(&stdout);
    let Some(origin_repo) = parse_github_remote_repository(&origin_url) else {
        return Err(SessionRuntimeError::DurableFailure(format!(
            "origin remote is not a GitHub repository matching the {label} URL"
        )));
    };
    if !origin_repo.eq_ignore_ascii_case(target_repo) {
        return Err(SessionRuntimeError::DurableFailure(format!(
            "{label} repository {target_repo} does not match origin repository {origin_repo}"
        )));
    }
    Ok(())
}

fn lookup_github_metadata_with(
    workspace_root: &Path,
    source: &GitHubSourceRef,
    single_repo: bool,
    run_gh: ProcessRunner<'_>,
    run_git: ProcessRunner<'_>,
) -> Result<LookedUpGitHubSource, SessionRuntimeError> {
    let mut pinned_url = None;
    if source.kind == GitHubSourceKind::PullRequest && !single_repo {
        return Err(SessionRuntimeError::DurableFailure(
            "PR-seeded sessions require a single Git repository workspace".to_owned(),
        ));
    }
    if let Some(target_repo) = source.repository.as_deref() {
        verify_origin_matches(workspace_root, source.kind, target_repo, run_git)?;
    } else if let Some(origin_repo) = origin_github_repository(workspace_root, run_git) {
        // Pin shorthand PR/Issue lookups to `origin` when it is a GitHub remote
        // so `gh` cannot resolve a different `upstream` remote.
        let segment = match source.kind {
            GitHubSourceKind::PullRequest => "pull",
            GitHubSourceKind::Issue => "issues",
        };
        pinned_url = Some(format!(
            "https://github.com/{origin_repo}/{segment}/{}",
            source.number
        ));
    } else if source.kind == GitHubSourceKind::PullRequest {
        return Err(SessionRuntimeError::DurableFailure(
            "PR lookup requires an origin remote pointing to a GitHub repository".to_owned(),
        ));
    }

    let gh_arg = pinned_url.unwrap_or_else(|| source.gh_argument());
    let gh_observation = match source.kind {
        GitHubSourceKind::PullRequest => run_gh(
            workspace_root,
            &[
                "pr",
                "view",
                "--json",
                "number,title,url,body,headRefName,baseRefName,author,isCrossRepository",
                "--",
                &gh_arg,
            ],
        ),
        GitHubSourceKind::Issue => run_gh(
            workspace_root,
            &[
                "issue",
                "view",
                "--json",
                "number,title,url,body,author",
                "--",
                &gh_arg,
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

    let (metadata, is_cross_repository) = parse_gh_metadata_json(source, &stdout)?;
    let default_name = derive_session_name(metadata.kind, metadata.number, &metadata.title);
    let initial_memo = build_initial_memo(&metadata);
    Ok(LookedUpGitHubSource {
        default_name,
        initial_memo,
        metadata,
        // Fail closed on PRs: only run unsandboxed workspace setup_commands when
        // `gh` explicitly confirms the PR is same-repository (`isCrossRepository: false`).
        skip_setup_commands: source.kind == GitHubSourceKind::PullRequest
            && is_cross_repository != Some(false),
    })
}

fn fetch_pr_head_ref_with(
    workspace_root: &Path,
    number: u64,
    run_git: ProcessRunner<'_>,
) -> Result<String, SessionRuntimeError> {
    let local_ref = format!("refs/remotes/origin/pr/{number}");
    let refspec = format!("+refs/pull/{number}/head:{local_ref}");
    match run_git(workspace_root, &["fetch", "--no-tags", "origin", &refspec]) {
        ChildOutputObservation::Success { .. } => Ok(local_ref),
        ChildOutputObservation::TimedOut => Err(SessionRuntimeError::DurableFailure(format!(
            "timed out fetching PR #{number} from origin"
        ))),
        _ => Err(SessionRuntimeError::DurableFailure(format!(
            "failed to fetch PR #{number} head commit from origin"
        ))),
    }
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
    #[serde(default, rename = "isCrossRepository")]
    is_cross_repository: Option<bool>,
}

fn parse_gh_metadata_json(
    source: &GitHubSourceRef,
    raw: &[u8],
) -> Result<(GitHubSourceMetadata, Option<bool>), SessionRuntimeError> {
    let parsed: GhItemPayload = serde_json::from_slice(raw).map_err(|_| {
        SessionRuntimeError::DurableFailure("gh returned invalid PR/Issue JSON".to_owned())
    })?;
    if parsed.number != source.number || parsed.title.trim().is_empty() {
        return Err(SessionRuntimeError::DurableFailure(
            "gh returned incomplete or mismatched PR/Issue metadata".to_owned(),
        ));
    }
    Ok((
        GitHubSourceMetadata {
            kind: source.kind,
            number: parsed.number,
            title: parsed.title,
            url: parsed.url,
            body: parsed.body,
            author: parsed.author.and_then(|author| author.login),
            head_ref: parsed.head_ref_name,
            base_ref: parsed.base_ref_name,
        },
        parsed.is_cross_repository,
    ))
}

/// Atomically seed the initial session scratchpad memo when the session has not
/// yet had any note entry created (preserving both existing notes and explicit
/// user clears).
pub(super) fn seed_session_memo(workspace_root: &Path, session_id: SessionId, memo: &str) {
    let store = WorkspaceStateStore::new(workspace_root);
    let trimmed = memo.trim();
    if trimmed.is_empty() {
        return;
    }
    if let Err(error) = store.transact(|tx| {
        let mut state = WorkspaceState::for_update(tx.load()?, Utc::now());
        if state.session_notes.contains_key(&session_id) {
            return Ok(());
        }
        let scratchpad = Scratchpad {
            note: Some(trimmed.to_owned()),
            ..Scratchpad::default()
        };
        state.session_notes.insert(session_id, scratchpad);
        tx.save(&state)
    }) {
        usagi_core::infrastructure::error_log::ErrorLog::record(&format!(
            "failed to seed initial scratchpad memo for session {session_id}: {error:#}"
        ));
    }
}

/// Machine-readable summary attached to the `SessionAction::Create` reply body
/// when a session was created from a PR or Issue.
pub(super) fn source_summary_json(metadata: &GitHubSourceMetadata) -> Value {
    serde_json::json!({
        "kind": metadata.kind.as_str(),
        "number": metadata.number,
        "title": sanitize_presentation_line(metadata.title.trim()),
        "url": sanitize_presentation_line(metadata.url.trim()),
    })
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::fs;
    use std::sync::Mutex;

    use serde_json::json;
    use usagi_core::domain::id::{DaemonGeneration, OperationId};
    use usagi_core::usecase::note;
    use usagi_daemon::infrastructure::session_lifecycle::FileSessionLifecycle;
    use usagi_daemon::infrastructure::session_worktree::SystemSessionWorktreeIo;

    use super::*;

    fn ok_stdout(text: &str) -> ChildOutputObservation {
        ChildOutputObservation::Success {
            stdout: text.as_bytes().to_vec(),
            stderr: Vec::new(),
        }
    }

    #[test]
    fn extract_create_source_request_trims_and_validates_combinations() {
        assert_eq!(
            extract_create_source_request(&json!({"name": " alpha "})).unwrap(),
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
                &json!({"name": " custom ", "issue": "https://github.com/o/r/issues/7", "base_ref": "refs/heads/main"}),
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
            extract_create_source_request(&json!({"name": "   ", "pr": "12", "issue": "   "}))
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

        for invalid in [
            json!({}),
            json!({"name": ""}),
            json!({"name": "   "}),
            json!({"name": "bad/name"}),
            json!({"name": "bad/name", "pr": "42"}),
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
    fn build_gh_command_confines_git_and_gh_environment() {
        let cmd = build_gh_command(Path::new("/repo"), &["pr", "view", "42"]);
        let envs: Vec<(String, Option<String>)> = cmd
            .get_envs()
            .map(|(k, v)| {
                (
                    k.to_string_lossy().into_owned(),
                    v.map(|val| val.to_string_lossy().into_owned()),
                )
            })
            .collect();
        assert!(envs.contains(&("GH_REPO".to_owned(), None)));
        assert!(envs.contains(&("GH_CONFIG_DIR".to_owned(), None)));
        assert!(envs.contains(&("GH_BROWSER".to_owned(), None)));
        assert!(envs.contains(&("BROWSER".to_owned(), None)));
        assert!(envs.contains(&("GH_PROMPT_DISABLED".to_owned(), Some("1".to_owned()))));
        assert!(envs.contains(&("GH_PAGER".to_owned(), Some(String::new()))));
        assert!(envs.contains(&("PAGER".to_owned(), Some(String::new()))));
        assert!(envs.contains(&("GIT_TERMINAL_PROMPT".to_owned(), Some("0".to_owned()))));
        assert!(
            envs.iter()
                .any(|(k, v)| k == "GIT_CONFIG_COUNT" && v.is_some())
        );
    }

    fn sample_looked_up(kind: GitHubSourceKind, number: u64, name: &str) -> LookedUpGitHubSource {
        LookedUpGitHubSource {
            default_name: name.to_owned(),
            initial_memo: format!("# {} #{number}: Sample", kind.as_str()),
            metadata: GitHubSourceMetadata {
                kind,
                number,
                title: "Sample".into(),
                url: String::new(),
                body: String::new(),
                author: None,
                head_ref: None,
                base_ref: None,
            },
            skip_setup_commands: false,
        }
    }

    fn temp_git_session_runtime() -> (tempfile::TempDir, std::path::PathBuf, Mutex<SessionRuntime>)
    {
        let dir = tempfile::tempdir().unwrap();
        let data_home = dir.path().join("home");
        let state_dir = dir.path().join("sessions");
        let repo = dir.path().join("repo");
        fs::create_dir_all(&data_home).unwrap();
        fs::create_dir_all(&repo).unwrap();
        let git = |args: &[&str]| {
            let status = confined_git_command(&repo)
                .args(args)
                .status()
                .expect("git");
            assert!(status.success(), "git {args:?} failed");
        };
        git(&["init", "-q"]);
        git(&["config", "user.name", "Test"]);
        git(&["config", "user.email", "test@example.com"]);
        fs::write(repo.join("README.md"), "init\n").unwrap();
        git(&["add", "README.md"]);
        git(&["commit", "-q", "-m", "init"]);
        git(&["update-ref", "refs/remotes/origin/pr/42", "HEAD"]);
        let runtime = Mutex::new(
            SessionRuntime::open_at(
                repo.clone(),
                FileSessionLifecycle::new(&state_dir),
                &data_home,
                DaemonGeneration::new(),
                super::super::SystemGit,
                SystemSessionWorktreeIo::unreported(),
            )
            .unwrap(),
        );
        (dir, repo, runtime)
    }

    #[test]
    fn caller_context_extracts_authenticated_mcp_metadata() {
        use usagi_core::domain::agent::CallerRef;
        use usagi_core::domain::id::{
            AgentContinuationRef, AgentId, AgentRuntimeId, AgentRuntimeRef, TerminalId,
            TerminalRef, WorkspaceId, WorktreeId,
        };
        use usagi_core::domain::terminal_launch::TerminalLaunchScope;
        use usagi_daemon::usecase::agent_ipc::AuthenticatedDispatchCaller;

        assert_eq!(
            CreateCallerContext::from_authenticated(None),
            CreateCallerContext::default()
        );
        let workspace_id = WorkspaceId::new();
        let session_id = SessionId::new();
        let worktree_id = WorktreeId::new();
        let agent_id = AgentId::new();
        let continuation = AgentContinuationRef::new();
        let ctx = AuthenticatedDispatchCaller {
            workspace_id,
            run_id: OperationId::new(),
            continuation: Some(continuation),
            caller: CallerRef {
                agent_id,
                session_id: Some(session_id),
            },
            runtime: AgentRuntimeRef {
                agent_runtime_id: AgentRuntimeId::new(),
                terminal: TerminalRef {
                    workspace_id,
                    session_id: Some(session_id),
                    worktree_id,
                    terminal_id: TerminalId::new(),
                    daemon_generation: DaemonGeneration::new(),
                },
                session_id: Some(session_id),
            },
            terminal_scope: TerminalLaunchScope {
                workspace_id,
                session_id: Some(session_id),
                worktree_id,
            },
        };
        let caller = CreateCallerContext::from_authenticated(Some(&ctx));
        assert_eq!(
            caller,
            CreateCallerContext {
                parent_session_id: Some(session_id),
                creator_agent_id: Some(agent_id),
                creator_continuation: Some(continuation),
            }
        );
        let issue = GitHubSourceRef::parse(GitHubSourceKind::Issue, "9").unwrap();
        let replay_key = github_source_replay_key(
            &json!({"base_ref": "refs/heads/main", "role": "worker"}),
            Some("custom"),
            &issue,
            caller,
        );
        assert!(replay_key.contains(&session_id.to_string()));
        assert!(replay_key.contains(&agent_id.to_string()));
        assert!(replay_key.contains(&continuation.to_string()));
    }

    #[test]
    fn lookup_and_fetch_validate_origin_and_sanitize_summary() {
        let root = Path::new("/repo");
        let pr_url_ref = GitHubSourceRef::parse(
            GitHubSourceKind::PullRequest,
            "https://github.com/kkyosuke/usagi/pull/42",
        )
        .unwrap();
        let issue_ref = GitHubSourceRef::parse(GitHubSourceKind::Issue, "9").unwrap();

        let mut ok_gh = |_: &Path, args: &[&str]| {
            assert_eq!(args[args.len() - 2], "--");
            if args[0] == "pr" {
                assert_eq!(
                    args[args.len() - 1],
                    "https://github.com/kkyosuke/usagi/pull/42"
                );
                ok_stdout(
                    r#"{"number":42,"title":"Fix\u001b[31m diff modal","url":"https://github.com/kkyosuke/usagi/pull/42\n","body":"Details here","headRefName":"feat/diff","baseRefName":"main","author":{"login":"kkyosuke"}}"#,
                )
            } else {
                assert_eq!(
                    args[args.len() - 1],
                    "https://github.com/kkyosuke/usagi/issues/9"
                );
                ok_stdout(
                    r#"{"number":9,"title":"Track crash","url":"https://github.com/kkyosuke/usagi/issues/9","body":"Steps","author":{"login":"alice"}}"#,
                )
            }
        };
        let mut ok_git = |_: &Path, args: &[&str]| {
            if args == ["remote", "get-url", "origin"] {
                ok_stdout("git@github.com:kkyosuke/usagi.git\n")
            } else {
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
            }
        };

        let looked_up_pr =
            lookup_github_metadata_with(root, &pr_url_ref, true, &mut ok_gh, &mut ok_git).unwrap();
        assert_eq!(looked_up_pr.default_name, "pr-42-fix-diff-modal");
        assert!(looked_up_pr.initial_memo.contains("# PR #42: Fix"));
        assert!(
            looked_up_pr
                .initial_memo
                .contains("Branch: feat/diff -> main")
        );
        let summary = source_summary_json(&looked_up_pr.metadata);
        assert_eq!(summary["kind"], "pr");
        assert_eq!(summary["number"], 42);
        assert!(!summary["title"].as_str().unwrap().contains('\x1b'));
        assert!(!summary["url"].as_str().unwrap().contains('\n'));
        assert_eq!(
            fetch_pr_head_ref_with(root, 42, &mut ok_git).unwrap(),
            "refs/remotes/origin/pr/42"
        );

        // Numeric PR ref without repository pins to the GitHub origin URL when available.
        let plain_pr_ref = GitHubSourceRef::parse(GitHubSourceKind::PullRequest, "#42").unwrap();
        let looked_up_plain_pr =
            lookup_github_metadata_with(root, &plain_pr_ref, true, &mut ok_gh, &mut ok_git)
                .unwrap();
        assert_eq!(looked_up_plain_pr.default_name, "pr-42-fix-diff-modal");

        let looked_up_issue =
            lookup_github_metadata_with(root, &issue_ref, false, &mut ok_gh, &mut ok_git).unwrap();
        assert_eq!(looked_up_issue.default_name, "issue-9-track-crash");
    }

    #[test]
    fn lookup_rejects_mismatched_and_non_github_origins() {
        let root = Path::new("/repo");
        let pr_url_ref = GitHubSourceRef::parse(
            GitHubSourceKind::PullRequest,
            "https://github.com/kkyosuke/usagi/pull/42",
        )
        .unwrap();
        let plain_pr_ref = GitHubSourceRef::parse(GitHubSourceKind::PullRequest, "#42").unwrap();
        let foreign_pr_ref = GitHubSourceRef::parse(
            GitHubSourceKind::PullRequest,
            "https://github.com/other/repo/pull/42",
        )
        .unwrap();
        let foreign_issue_ref = GitHubSourceRef::parse(
            GitHubSourceKind::Issue,
            "https://github.com/other/repo/issues/9",
        )
        .unwrap();
        let gh_calls = Cell::new(0usize);
        let mut counting_gh = |_: &Path, _: &[&str]| {
            gh_calls.set(gh_calls.get() + 1);
            ChildOutputObservation::ExitFailure
        };
        let mut github_origin =
            |_: &Path, _: &[&str]| ok_stdout("git@github.com:kkyosuke/usagi.git\n");
        let mut non_github_origin = |_: &Path, _: &[&str]| ok_stdout("/tmp/local-origin.git\n");
        let mut missing_origin = |_: &Path, _: &[&str]| ChildOutputObservation::ExitFailure;

        assert!(matches!(
            lookup_github_metadata_with(root, &foreign_pr_ref, true, &mut counting_gh, &mut github_origin),
            Err(SessionRuntimeError::DurableFailure(msg)) if msg.contains("does not match origin")
        ));
        assert!(matches!(
            lookup_github_metadata_with(root, &foreign_issue_ref, false, &mut counting_gh, &mut github_origin),
            Err(SessionRuntimeError::DurableFailure(msg)) if msg.contains("does not match origin")
        ));
        assert!(matches!(
            lookup_github_metadata_with(root, &pr_url_ref, true, &mut counting_gh, &mut non_github_origin),
            Err(SessionRuntimeError::DurableFailure(msg)) if msg.contains("not a GitHub repository")
        ));
        assert!(matches!(
            lookup_github_metadata_with(root, &plain_pr_ref, true, &mut counting_gh, &mut non_github_origin),
            Err(SessionRuntimeError::DurableFailure(msg)) if msg.contains("GitHub repository")
        ));
        assert!(matches!(
            lookup_github_metadata_with(root, &pr_url_ref, true, &mut counting_gh, &mut missing_origin),
            Err(SessionRuntimeError::DurableFailure(msg)) if msg.contains("origin remote")
        ));
        assert_eq!(gh_calls.get(), 0);
        assert!(matches!(
            lookup_github_metadata_with(
                root,
                &pr_url_ref,
                true,
                &mut counting_gh,
                &mut github_origin
            ),
            Err(SessionRuntimeError::DurableFailure(_))
        ));
        assert_eq!(gh_calls.get(), 1);
    }

    #[test]
    fn lookup_and_fetch_surface_gh_json_and_git_errors() {
        let root = Path::new("/repo");
        let pr_ref = GitHubSourceRef::parse(GitHubSourceKind::PullRequest, "42").unwrap();
        let issue_ref = GitHubSourceRef::parse(GitHubSourceKind::Issue, "9").unwrap();
        let mut git_fail = |_: &Path, _: &[&str]| ChildOutputObservation::ExitFailure;
        let gh_fail_calls = Cell::new(0usize);
        let mut gh_fail = |_: &Path, _: &[&str]| {
            gh_fail_calls.set(gh_fail_calls.get() + 1);
            ChildOutputObservation::ExitFailure
        };
        assert!(matches!(
            lookup_github_metadata_with(root, &pr_ref, false, &mut gh_fail, &mut git_fail),
            Err(SessionRuntimeError::DurableFailure(_))
        ));
        assert_eq!(gh_fail_calls.get(), 0);
        let mut gh_timeout = |_: &Path, _: &[&str]| ChildOutputObservation::TimedOut;
        assert!(matches!(
            lookup_github_metadata_with(root, &issue_ref, true, &mut gh_timeout, &mut git_fail),
            Err(SessionRuntimeError::DurableFailure(msg)) if msg.contains("timed out")
        ));
        let mut gh_large = |_: &Path, _: &[&str]| ChildOutputObservation::OutputTooLarge;
        assert!(matches!(
            lookup_github_metadata_with(root, &issue_ref, true, &mut gh_large, &mut git_fail),
            Err(SessionRuntimeError::DurableFailure(msg)) if msg.contains("limit")
        ));
        assert!(matches!(
            lookup_github_metadata_with(root, &issue_ref, true, &mut gh_fail, &mut git_fail),
            Err(SessionRuntimeError::DurableFailure(msg)) if msg.contains("issue #9")
        ));
        assert_eq!(gh_fail_calls.get(), 1);
        let mut bad_json = |_: &Path, _: &[&str]| ok_stdout("{not-json");
        assert!(matches!(
            lookup_github_metadata_with(root, &issue_ref, true, &mut bad_json, &mut git_fail),
            Err(SessionRuntimeError::DurableFailure(msg)) if msg.contains("invalid")
        ));
        let mut mismatched_num =
            |_: &Path, _: &[&str]| ok_stdout(r#"{"number":10,"title":"Wrong"}"#);
        assert!(matches!(
            lookup_github_metadata_with(
                root,
                &issue_ref,
                true,
                &mut mismatched_num,
                &mut git_fail
            ),
            Err(SessionRuntimeError::DurableFailure(msg)) if msg.contains("mismatched")
        ));
        let mut empty_title = |_: &Path, _: &[&str]| ok_stdout(r#"{"number":9,"title":"  "}"#);
        assert!(matches!(
            lookup_github_metadata_with(root, &issue_ref, true, &mut empty_title, &mut git_fail),
            Err(SessionRuntimeError::DurableFailure(msg)) if msg.contains("incomplete")
        ));
        let mut git_timeout = |_: &Path, _: &[&str]| ChildOutputObservation::TimedOut;
        assert!(matches!(
            fetch_pr_head_ref_with(root, 42, &mut git_timeout),
            Err(SessionRuntimeError::DurableFailure(msg)) if msg.contains("timed out")
        ));
        assert!(matches!(
            fetch_pr_head_ref_with(root, 42, &mut git_fail),
            Err(SessionRuntimeError::DurableFailure(msg)) if msg.contains("failed to fetch")
        ));
    }

    #[test]
    fn perform_github_source_create_enforces_authorization_before_side_effects() {
        let (_dir, repo, runtime) = temp_git_session_runtime();
        let pr_ref = GitHubSourceRef::parse(GitHubSourceKind::PullRequest, "42").unwrap();
        let caller = CreateCallerContext::default();
        let lookup_calls = Cell::new(0usize);
        let fetch_calls = Cell::new(0usize);
        let deny = |_: &str| Err(SessionRuntimeError::PermissionDenied);
        let mut count_lookup = |_: &Path, _: &GitHubSourceRef| {
            lookup_calls.set(lookup_calls.get() + 1);
            Ok(sample_looked_up(
                GitHubSourceKind::PullRequest,
                42,
                "pr-42-fix",
            ))
        };
        let mut count_fetch = |_: &Path, number: u64| {
            fetch_calls.set(fetch_calls.get() + 1);
            Ok(format!("refs/remotes/origin/pr/{number}"))
        };

        // Direct build_create_payload without github_source_key omits the field.
        let named_payload = build_create_payload(&json!({}), "plain", None, caller, None);
        assert_eq!(named_payload["name"], "plain");
        assert!(named_payload.get("github_source_key").is_none());

        // Production wrappers fail before gh/git when explicit name is unauthorized.
        let wrapper_payload = json!({"name": "forbidden", "pr": "42"});
        for wrapper in [
            perform_github_source_create,
            perform_github_source_delegated_create,
        ] {
            let op_wrapper = OperationId::new().to_string();
            let wrapper_err = wrapper(
                &runtime,
                &super::super::SystemGit,
                &repo,
                GitHubCreateRequest {
                    operation_id: &op_wrapper,
                    payload: &wrapper_payload,
                    explicit_name: Some("forbidden".into()),
                    source: &pr_ref,
                    caller,
                },
                &deny,
            )
            .err()
            .unwrap();
            assert_eq!(wrapper_err, SessionRuntimeError::PermissionDenied);
        }

        // Unauthorized explicit name fails BEFORE lookup or fetch runs.
        let op_explicit = OperationId::new().to_string();
        let payload = json!({"name": "forbidden", "pr": "42"});
        let err = perform_github_source_create_with(
            &runtime,
            &super::super::SystemGit,
            &repo,
            GitHubCreateRequest {
                operation_id: &op_explicit,
                payload: &payload,
                explicit_name: Some("forbidden".into()),
                source: &pr_ref,
                caller,
            },
            &deny,
            &mut count_lookup,
            &mut count_fetch,
        )
        .err()
        .unwrap();
        assert_eq!(err, SessionRuntimeError::PermissionDenied);
        assert_eq!(lookup_calls.get(), 0);
        assert_eq!(fetch_calls.get(), 0);

        // Unauthorized derived name fails AFTER lookup and BEFORE mutating git fetch.
        let op_derived = OperationId::new().to_string();
        let payload = json!({"pr": "42"});
        let err = perform_github_source_create_with(
            &runtime,
            &super::super::SystemGit,
            &repo,
            GitHubCreateRequest {
                operation_id: &op_derived,
                payload: &payload,
                explicit_name: None,
                source: &pr_ref,
                caller,
            },
            &deny,
            &mut count_lookup,
            &mut count_fetch,
        )
        .err()
        .unwrap();
        assert_eq!(err, SessionRuntimeError::PermissionDenied);
        assert_eq!(lookup_calls.get(), 1);
        assert_eq!(fetch_calls.get(), 0);
        assert_eq!(count_fetch(&repo, 42).unwrap(), "refs/remotes/origin/pr/42");
        assert_eq!(fetch_calls.get(), 1);
    }

    #[test]
    fn perform_github_source_create_replays_idempotently_and_detects_conflicts() {
        let (_dir, repo, runtime) = temp_git_session_runtime();
        let pr_ref = GitHubSourceRef::parse(GitHubSourceKind::PullRequest, "42").unwrap();
        let issue_ref = GitHubSourceRef::parse(GitHubSourceKind::Issue, "9").unwrap();
        let caller = CreateCallerContext::default();

        let auth_calls = Cell::new(0usize);
        let lookup_calls = Cell::new(0usize);
        let fetch_calls = Cell::new(0usize);
        let allow_auth = |_: &str| {
            auth_calls.set(auth_calls.get() + 1);
            Ok(())
        };
        let mut run_lookup = |_: &Path, _: &GitHubSourceRef| {
            lookup_calls.set(lookup_calls.get() + 1);
            Ok(sample_looked_up(
                GitHubSourceKind::PullRequest,
                42,
                "pr-42-fix",
            ))
        };
        let mut run_fetch = |_: &Path, number: u64| {
            fetch_calls.set(fetch_calls.get() + 1);
            Ok(format!("refs/remotes/origin/pr/{number}"))
        };

        let op_pr = OperationId::new().to_string();
        let pr_payload = json!({"pr": "42"});
        let first = perform_github_source_create_with(
            &runtime,
            &super::super::SystemGit,
            &repo,
            GitHubCreateRequest {
                operation_id: &op_pr,
                payload: &pr_payload,
                explicit_name: None,
                source: &pr_ref,
                caller,
            },
            &allow_auth,
            &mut run_lookup,
            &mut run_fetch,
        )
        .unwrap();
        assert_eq!(first.effective_name.as_deref(), Some("pr-42-fix"));
        assert!(first.resolved.is_some());
        assert_eq!(auth_calls.get(), 1);
        assert_eq!(lookup_calls.get(), 1);
        assert_eq!(fetch_calls.get(), 1);

        // Replay with identical request skips authorize, lookup, and fetch completely.
        let replay = perform_github_source_create_with(
            &runtime,
            &super::super::SystemGit,
            &repo,
            GitHubCreateRequest {
                operation_id: &op_pr,
                payload: &pr_payload,
                explicit_name: None,
                source: &pr_ref,
                caller,
            },
            &allow_auth,
            &mut run_lookup,
            &mut run_fetch,
        )
        .unwrap();
        assert_eq!(replay.effective_name.as_deref(), Some("pr-42-fix"));
        assert!(replay.resolved.is_none());
        assert_eq!(auth_calls.get(), 1);
        assert_eq!(lookup_calls.get(), 1);
        assert_eq!(fetch_calls.get(), 1);

        // Reusing op_pr with a different source fails with IdempotencyConflict before lookup/fetch.
        let issue_payload = json!({"issue": "9"});
        let conflict = perform_github_source_create_with(
            &runtime,
            &super::super::SystemGit,
            &repo,
            GitHubCreateRequest {
                operation_id: &op_pr,
                payload: &issue_payload,
                explicit_name: None,
                source: &issue_ref,
                caller,
            },
            &allow_auth,
            &mut run_lookup,
            &mut run_fetch,
        )
        .err()
        .unwrap();
        assert_eq!(conflict, SessionRuntimeError::IdempotencyConflict);
        assert_eq!(auth_calls.get(), 1);
        assert_eq!(lookup_calls.get(), 1);
        assert_eq!(fetch_calls.get(), 1);
    }

    #[test]
    fn perform_github_source_create_handles_invalid_operation_and_named_issue() {
        let (_dir, repo, runtime) = temp_git_session_runtime();
        let pr_ref = GitHubSourceRef::parse(GitHubSourceKind::PullRequest, "42").unwrap();
        let issue_ref = GitHubSourceRef::parse(GitHubSourceKind::Issue, "9").unwrap();
        let caller = CreateCallerContext::default();
        let auth_calls = Cell::new(0usize);
        let lookup_calls = Cell::new(0usize);
        let fetch_calls = Cell::new(0usize);
        let allow_auth = |_: &str| {
            auth_calls.set(auth_calls.get() + 1);
            Ok(())
        };
        let mut run_lookup = |_: &Path, _: &GitHubSourceRef| {
            lookup_calls.set(lookup_calls.get() + 1);
            Ok(sample_looked_up(GitHubSourceKind::Issue, 9, "issue-9-bug"))
        };
        let mut run_fetch = |_: &Path, number: u64| {
            fetch_calls.set(fetch_calls.get() + 1);
            Ok(format!("refs/remotes/origin/pr/{number}"))
        };

        let invalid_op = perform_github_source_create_with(
            &runtime,
            &super::super::SystemGit,
            &repo,
            GitHubCreateRequest {
                operation_id: "not-a-uuid",
                payload: &json!({"pr": "42"}),
                explicit_name: None,
                source: &pr_ref,
                caller,
            },
            &allow_auth,
            &mut run_lookup,
            &mut run_fetch,
        )
        .err()
        .unwrap();
        assert_eq!(invalid_op, SessionRuntimeError::InvalidOperation);
        assert_eq!(lookup_calls.get(), 0);
        assert_eq!(fetch_calls.get(), 0);

        let op_issue = OperationId::new().to_string();
        let named_issue = json!({"name": "custom-issue", "issue": "9"});
        let issue_outcome = perform_github_source_create_with(
            &runtime,
            &super::super::SystemGit,
            &repo,
            GitHubCreateRequest {
                operation_id: &op_issue,
                payload: &named_issue,
                explicit_name: Some("custom-issue".into()),
                source: &issue_ref,
                caller,
            },
            &allow_auth,
            &mut run_lookup,
            &mut run_fetch,
        )
        .unwrap();
        assert_eq!(
            issue_outcome.effective_name.as_deref(),
            Some("custom-issue")
        );
        assert_eq!(auth_calls.get(), 1);
        assert_eq!(lookup_calls.get(), 1);
        assert_eq!(fetch_calls.get(), 0);
        assert_eq!(run_fetch(&repo, 9).unwrap(), "refs/remotes/origin/pr/9");

        let op_delegated_issue = OperationId::new().to_string();
        let delegated_issue = json!({"name": "delegated-issue", "issue": "9"});
        let delegated_outcome = perform_github_source_create_inner(
            &runtime,
            &super::super::SystemGit,
            &repo,
            GitHubCreateRequest {
                operation_id: &op_delegated_issue,
                payload: &delegated_issue,
                explicit_name: Some("delegated-issue".into()),
                source: &issue_ref,
                caller,
            },
            true,
            &allow_auth,
            &mut run_lookup,
            &mut run_fetch,
        )
        .unwrap();
        assert_eq!(
            delegated_outcome.effective_name.as_deref(),
            Some("delegated-issue")
        );
    }

    #[test]
    fn seed_session_memo_writes_once_and_respects_existing_or_explicitly_cleared_note() {
        let dir = tempfile::tempdir().unwrap();
        let id = SessionId::new();
        let store = WorkspaceStateStore::new(dir.path());

        // Empty memo is a no-op.
        seed_session_memo(dir.path(), id, "   ");
        assert!(store.load().unwrap().is_none());

        seed_session_memo(dir.path(), id, "# PR #1: Fix");
        assert_eq!(
            note::read(&store, note::Target::Managed(id))
                .unwrap()
                .note
                .as_deref(),
            Some("# PR #1: Fix")
        );
        // Seeding another session shares the annotation timestamp.
        let future = chrono::DateTime::<Utc>::MAX_UTC - chrono::Duration::seconds(1);
        note::set_note(&store, note::Target::Root, "other memo", future).unwrap();
        seed_session_memo(dir.path(), SessionId::new(), "second session");
        let seeded = store.load().unwrap().unwrap();
        assert!(seeded.updated_at > future);
        // Existing note is preserved on idempotent re-seed.
        seed_session_memo(dir.path(), id, "overwrite attempt");
        assert_eq!(store.load().unwrap().unwrap(), seeded);
        assert_eq!(
            note::read(&store, note::Target::Managed(id))
                .unwrap()
                .note
                .as_deref(),
            Some("# PR #1: Fix")
        );
        // Explicitly cleared note is respected and not overwritten.
        note::set_note(&store, note::Target::Managed(id), "", Utc::now()).unwrap();
        seed_session_memo(dir.path(), id, "reseed after clear");
        assert_eq!(
            note::read(&store, note::Target::Managed(id)).unwrap().note,
            None
        );

        // Store write failure is logged rather than panicking.
        let broken = tempfile::tempdir().unwrap();
        let broken_store = WorkspaceStateStore::new(broken.path());
        fs::create_dir_all(broken_store.state_path()).unwrap();
        seed_session_memo(broken.path(), id, "# PR #2: Broken store");
        assert!(broken_store.load().is_err());
    }

    #[test]
    fn build_gh_command_confines_host_and_shorthand_pr_pins_github_origin() {
        let root = Path::new("/repo");
        let command = build_gh_command(root, &["pr", "view", "42"]);
        let removed: Vec<_> = command
            .get_envs()
            .filter(|(_, value)| value.is_none())
            .map(|(key, _)| key.to_string_lossy().into_owned())
            .collect();
        assert!(removed.iter().any(|key| key == "GH_REPO"));
        assert!(removed.iter().any(|key| key == "GH_HOST"));
        assert!(removed.iter().any(|key| key == "GH_CONFIG_DIR"));
        assert!(removed.iter().any(|key| key == "GH_BROWSER"));
        assert!(removed.iter().any(|key| key == "BROWSER"));
        assert!(removed.iter().any(|key| key == "GH_ENTERPRISE_TOKEN"));
        assert!(removed.iter().any(|key| key == "GITHUB_ENTERPRISE_TOKEN"));

        let plain_pr = GitHubSourceRef::parse(GitHubSourceKind::PullRequest, "#42").unwrap();
        let plain_issue = GitHubSourceRef::parse(GitHubSourceKind::Issue, "#42").unwrap();
        let mut seen_args = Vec::new();
        let mut record_gh = |_: &Path, args: &[&str]| {
            assert_eq!(args[args.len() - 2], "--");
            seen_args.push((*args.last().unwrap()).to_owned());
            ok_stdout(
                r#"{"number":42,"title":"Pin origin","url":"https://github.com/kkyosuke/usagi/pull/42","body":""}"#,
            )
        };
        let mut github_origin =
            |_: &Path, _: &[&str]| ok_stdout("git@github.com:kkyosuke/usagi.git\n");
        let _ =
            lookup_github_metadata_with(root, &plain_pr, true, &mut record_gh, &mut github_origin)
                .unwrap();

        let mut local_origin = |_: &Path, _: &[&str]| ok_stdout("/tmp/local-origin.git\n");
        assert!(matches!(
            lookup_github_metadata_with(root, &plain_pr, true, &mut record_gh, &mut local_origin),
            Err(SessionRuntimeError::DurableFailure(msg)) if msg.contains("GitHub repository")
        ));

        let mut missing_origin = |_: &Path, _: &[&str]| ChildOutputObservation::ExitFailure;
        assert!(matches!(
            lookup_github_metadata_with(root, &plain_pr, true, &mut record_gh, &mut missing_origin),
            Err(SessionRuntimeError::DurableFailure(msg)) if msg.contains("GitHub repository")
        ));

        let _ = lookup_github_metadata_with(
            root,
            &plain_issue,
            true,
            &mut record_gh,
            &mut github_origin,
        )
        .unwrap();
        let _ = lookup_github_metadata_with(
            root,
            &plain_issue,
            true,
            &mut record_gh,
            &mut local_origin,
        )
        .unwrap();

        assert_eq!(
            seen_args,
            vec![
                "https://github.com/kkyosuke/usagi/pull/42".to_owned(),
                "https://github.com/kkyosuke/usagi/issues/42".to_owned(),
                "42".to_owned(),
            ]
        );
    }

    #[test]
    fn run_git_confined_fetches_pr_ref_from_local_bare_origin_and_non_repo_refuses_pr() {
        let tmp = tempfile::tempdir().unwrap();
        let origin = tmp.path().join("origin.git");
        let work = tmp.path().join("work");
        let git = |cwd: &Path, args: &[&str]| {
            let status = confined_git_command(cwd).args(args).status().expect("git");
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

        let local_ref = fetch_pr_head_ref(&work, 55).unwrap();
        assert_eq!(local_ref, "refs/remotes/origin/pr/55");

        // Non-git directory triggers the single_repo == false refusal via lookup_github_metadata,
        // and invoking run_gh_cli directly exercises the bounded command wrapper safely.
        let plain_dir = tempfile::tempdir().unwrap();
        let _ = run_gh_cli(plain_dir.path(), &["--version"]);
        let pr_ref = GitHubSourceRef::parse(GitHubSourceKind::PullRequest, "55").unwrap();
        assert!(matches!(
            lookup_github_metadata(plain_dir.path(), &pr_ref),
            Err(SessionRuntimeError::DurableFailure(msg)) if msg.contains("single Git repository")
        ));
    }

    #[test]
    fn build_create_payload_strips_untrusted_source_key_and_scopes_caller_replies() {
        let caller = CreateCallerContext {
            parent_session_id: None,
            creator_agent_id: None,
            creator_continuation: None,
        };
        let stripped = build_create_payload(
            &json!({"name": "spoof", "github_source_key": "forged", "skip_setup_commands": true}),
            "real-name",
            None,
            caller,
            None,
        );
        assert_eq!(stripped["name"], "real-name");
        assert!(stripped.get("github_source_key").is_none());
        assert!(stripped.get("skip_setup_commands").is_none());

        let kept = build_create_payload(
            &json!({"name": "spoof"}),
            "real-name",
            None,
            caller,
            Some("pr:42"),
        );
        assert_eq!(kept["github_source_key"], "pr:42");

        let keep_id = SessionId::new();
        let other_id = SessionId::new();
        let mut body = json!({
            "sessions": [
                {"session_id": keep_id, "name": "mine"},
                {"session_id": other_id, "name": "theirs"},
            ]
        });
        scope_create_reply_for_caller(&mut body, Some(keep_id));
        let sessions = body["sessions"].as_array().unwrap();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0]["session_id"], json!(keep_id));

        // Removed-session replay (target_id == None) hides every sibling session.
        let mut replayed_removed = json!({
            "sessions": [
                {"session_id": other_id, "name": "theirs"},
            ]
        });
        scope_create_reply_for_caller(&mut replayed_removed, None);
        assert_eq!(
            replayed_removed["sessions"].as_array().unwrap().as_slice(),
            &[] as &[serde_json::Value]
        );

        // Missing sessions array is a clean no-op.
        let mut no_sessions = json!({"revision": 1});
        scope_create_reply_for_caller(&mut no_sessions, None);
        assert_eq!(no_sessions, json!({"revision": 1}));
    }

    #[test]
    fn cross_repository_fork_pr_marks_and_applies_skip_setup_commands() {
        let (_dir, repo, runtime) = temp_git_session_runtime();
        let pr_ref = GitHubSourceRef::parse(GitHubSourceKind::PullRequest, "#77").unwrap();
        let mut github_origin =
            |_: &Path, _: &[&str]| ok_stdout("git@github.com:kkyosuke/usagi.git\n");

        // Same-repository PR explicitly confirmed by `isCrossRepository: false` keeps setup_commands.
        let mut same_repo_gh = |_: &Path, _: &[&str]| {
            ok_stdout(
                r#"{"number":77,"title":"Same repo PR","url":"https://github.com/kkyosuke/usagi/pull/77","body":"body","isCrossRepository":false}"#,
            )
        };
        let same_repo = lookup_github_metadata_with(
            &repo,
            &pr_ref,
            true,
            &mut same_repo_gh,
            &mut github_origin,
        )
        .unwrap();
        assert!(!same_repo.skip_setup_commands);

        // Omitted `isCrossRepository` fails closed and skips setup_commands.
        let mut omitted_gh = |_: &Path, _: &[&str]| {
            ok_stdout(
                r#"{"number":77,"title":"Unknown PR","url":"https://github.com/kkyosuke/usagi/pull/77","body":"body"}"#,
            )
        };
        let omitted =
            lookup_github_metadata_with(&repo, &pr_ref, true, &mut omitted_gh, &mut github_origin)
                .unwrap();
        assert!(omitted.skip_setup_commands);

        let mut fork_gh = |_: &Path, _: &[&str]| {
            ok_stdout(
                r#"{"number":77,"title":"Fork PR","url":"https://github.com/kkyosuke/usagi/pull/77","body":"body","isCrossRepository":true}"#,
            )
        };
        let looked_up =
            lookup_github_metadata_with(&repo, &pr_ref, true, &mut fork_gh, &mut github_origin)
                .unwrap();
        assert!(looked_up.skip_setup_commands);

        // Configure a workspace setup command that would create a marker file
        // if setup ran; fork PR creation must skip it.
        fs::create_dir_all(repo.join(".usagi")).unwrap();
        fs::write(
            repo.join(".usagi/config.toml"),
            "[session]\nsetup_commands = [\"touch FORK_SETUP_RAN\"]\n",
        )
        .unwrap();

        let op_id = OperationId::new().to_string();
        let payload = json!({"pr": "#77"});
        let caller = CreateCallerContext::default();
        let allow_auth = |_: &str| Ok(());
        let mut run_lookup = |_: &Path, _: &GitHubSourceRef| Ok(looked_up.clone());
        let mut run_fetch = |_: &Path, _: u64| Ok("refs/remotes/origin/pr/42".to_owned());
        let outcome = perform_github_source_create_with(
            &runtime,
            &super::super::SystemGit,
            &repo,
            GitHubCreateRequest {
                operation_id: &op_id,
                payload: &payload,
                explicit_name: Some("fork-pr-77".to_owned()),
                source: &pr_ref,
                caller,
            },
            &allow_auth,
            &mut run_lookup,
            &mut run_fetch,
        )
        .unwrap();
        assert_eq!(outcome.effective_name.as_deref(), Some("fork-pr-77"));
        assert!(
            !repo
                .join(".usagi/sessions/fork-pr-77/FORK_SETUP_RAN")
                .exists()
        );
    }
}
