//! session runtime の振る舞いを固定するテスト。

use super::*;
use crate::infrastructure::session_lifecycle::FileSessionLifecycle;
use crate::infrastructure::session_worktree::SystemSessionWorktreeIo;
use crate::usecase::session_teardown::drain_pending_teardowns;
use std::sync::atomic::{AtomicUsize, Ordering};
use tempfile::TempDir;
use usagi_core::domain::session_lifecycle::{ManagedSession, SessionLifecycle};
use usagi_core::infrastructure::git::GitOutput;
use usagi_core::infrastructure::paths::project_data_dir;
use usagi_core::infrastructure::persistence::json_file;
use usagi_core::infrastructure::store::lifecycle::DaemonLifecycleStore;

#[test]
fn director_membership_survives_removing_ancestors_and_restart_for_old_and_new_records() {
    for legacy in [false, true] {
        let (tmp, mut runtime) = runtime(FakeSessionGit::ok());
        let director = AgentContinuationRef::new();
        let mut parent = None;
        let mut ids = Vec::new();
        for name in ["manager", "worker", "grandchild"] {
            let creator = if parent.is_none() {
                director
            } else {
                AgentContinuationRef::new()
            };
            runtime
                .handle(
                    SessionAction::Create,
                    &operation(),
                    &json!({
                        "name":name, "creator_agent_id":AgentId::new(),
                        "creator_continuation":creator, "parent_session_id":parent,
                        // A caller-supplied organization must never be trusted.
                        "director_continuation":AgentContinuationRef::new()
                    }),
                )
                .unwrap();
            parent = Some(runtime.session_id(name).unwrap());
            ids.push(parent.unwrap());
        }
        if legacy {
            let mut state = runtime.state().unwrap();
            for session in &mut state.sessions {
                session.director_continuation = None;
            }
            runtime
                .store
                .replace_if_revision(state.state_revision, &state)
                .unwrap();
        }
        assert!(
            runtime
                .session_conversations()
                .unwrap()
                .values()
                .all(|value| value.director == Some(director))
        );
        runtime
            .handle(
                SessionAction::Remove,
                &operation(),
                &json!({"name":"manager", "force":true}),
            )
            .unwrap();
        drop(runtime);
        let mut restored = open_fixture_runtime(
            tmp.path().to_path_buf(),
            &tmp.path().join("daemon"),
            DaemonGeneration::new(),
            FakeSessionGit::ok(),
            SystemSessionWorktreeIo::unreported(),
        )
        .unwrap();
        let state = restored.state().unwrap();
        assert_eq!(state.sessions.len(), 2);
        assert_eq!(state.sessions[0].parent_session_id, Some(ids[0]));
        assert_eq!(state.sessions[0].director_continuation, Some(director));
        assert_ne!(state.sessions[0].creator_continuation, Some(director));
        assert!(
            restored
                .session_conversations()
                .unwrap()
                .values()
                .all(|value| value.director == Some(director))
        );
        restored
            .handle(
                SessionAction::Remove,
                &operation(),
                &json!({"name":"worker", "force":true}),
            )
            .unwrap();
        assert_eq!(
            restored.state().unwrap().sessions[0].director_continuation,
            Some(director)
        );
        assert_eq!(
            restored.session_conversations().unwrap()[&ids[2]].director,
            Some(director)
        );
    }
}

#[test]
fn artifact_preparation_failure_can_be_removed_and_release_the_session_name() {
    use crate::infrastructure::session_worktree::SystemGit;
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("repository");
    let data = temp.path().join("data");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    std::fs::write(root.join("artifacts"), "project input").unwrap();
    for args in [
        vec!["init", "-b", "main"],
        vec!["add", "artifacts"],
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
        assert!(SystemGit.run(&root, &args).unwrap().success);
    }
    let runtime = Arc::new(Mutex::new(
        SessionRuntime::open_at(
            root.clone(),
            FileSessionLifecycle::new(&data.join("state")),
            &data,
            DaemonGeneration::new(),
            SystemGit,
            SystemSessionWorktreeIo::unreported(),
        )
        .unwrap(),
    ));
    assert!(
        perform_create(
            &runtime,
            &SystemGit,
            &operation(),
            &json!({"name":"blocked"})
        )
        .is_err()
    );
    assert!(!root.join(".usagi/sessions/blocked").exists());
    perform_remove(
        &runtime,
        &TeardownSignal::new(),
        &operation(),
        &json!({"name":"blocked"}),
    )
    .unwrap();
    let reports = drain_pending_teardowns(
        &SharedSessionTeardown::new(Arc::clone(&runtime)),
        &WorktreeTeardown::new(SystemGit, SystemSessionWorktreeIo::unreported()),
        &|| false,
    )
    .reports;
    assert_eq!(reports.len(), 1);
    assert!(
        reports[0].effect_error.is_none(),
        "{:?}",
        reports[0].effect_error
    );
    assert!(reports[0].finalize_error.is_none());
    assert_eq!(
        runtime.lock().unwrap().snapshot().unwrap()["sessions"]
            .as_array()
            .unwrap()
            .as_slice(),
        [] as [serde_json::Value; 0]
    );
    std::fs::remove_file(root.join("artifacts")).unwrap();
    assert!(SystemGit.run(&root, &["add", "-u"]).unwrap().success);
    assert!(
        SystemGit
            .run(
                &root,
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
    perform_create(
        &runtime,
        &SystemGit,
        &operation(),
        &json!({"name":"blocked"}),
    )
    .unwrap();
    assert!(
        root.join(".usagi/sessions/blocked/artifacts/.gitignore")
            .is_file()
    );
}

struct FakeSessionGit(bool);
impl FakeSessionGit {
    fn ok() -> Self {
        Self(true)
    }
    fn fail() -> Self {
        Self(false)
    }
}

struct FakeSessionWorktreeIo {
    occupied: bool,
    build_calls: Arc<AtomicUsize>,
}

struct SetupSessionWorktreeIo {
    calls: Arc<Mutex<Vec<(PathBuf, String)>>>,
    fail_on: Option<String>,
    after_command: Option<fn(&Arc<Mutex<SessionRuntime>>)>,
    runtime: Arc<Mutex<Option<std::sync::Weak<Mutex<SessionRuntime>>>>>,
    observed_unlocked: Arc<std::sync::atomic::AtomicBool>,
}

fn pending_create(step: SessionCreateStep) -> Option<Box<SessionCreateInFlight>> {
    match step {
        SessionCreateStep::Pending(in_flight) => Some(in_flight),
        SessionCreateStep::Done(_) => None,
    }
}

fn pending_initialize(completion: SessionCreateCompletion) -> Option<SessionInitializeInFlight> {
    match completion {
        SessionCreateCompletion::Initializing(in_flight) => Some(in_flight),
        SessionCreateCompletion::Done(_) => None,
    }
}

struct OrphanSessionWorktreeIo {
    entries: Vec<String>,
    linked: bool,
    remove_calls: Arc<AtomicUsize>,
}

impl SessionWorktreeIo for OrphanSessionWorktreeIo {
    fn path_occupied(&self, _: &Path) -> bool {
        true
    }
    fn canonical_path(&self, path: &Path) -> Option<PathBuf> {
        Some(path.into())
    }
    fn is_repo_root(&self, _: &Path) -> bool {
        false
    }
    fn is_linked_worktree(&self, _: &Path) -> bool {
        self.linked
    }
    fn session_entries(&self, _: &Path) -> anyhow::Result<Vec<String>> {
        Ok(self.entries.clone())
    }
    fn build_session_tree(
        &self,
        _: &dyn GitRunner,
        _: &Path,
        _: &Path,
        _: &str,
        _: Option<&str>,
    ) -> anyhow::Result<()> {
        Ok(())
    }
    fn run_setup_command(&self, _: &Path, _: &str) -> anyhow::Result<()> {
        Ok(())
    }
    fn remove_session_tree(&self, _: &dyn GitRunner, _: &Path, _: bool) -> anyhow::Result<()> {
        self.remove_calls.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

struct OrphanGit {
    branch: &'static str,
    dirty: bool,
    unmerged_commits: u64,
    calls: Arc<Mutex<Vec<Vec<String>>>>,
}

impl GitRunner for OrphanGit {
    fn run(&self, _: &Path, args: &[&str]) -> anyhow::Result<GitOutput> {
        self.calls
            .lock()
            .unwrap()
            .push(args.iter().map(|arg| (*arg).to_owned()).collect());
        if let Some(output) = teardown_ref_output(args) {
            return Ok(output);
        }
        let stdout = match args {
            ["symbolic-ref", "--quiet", "--short", "HEAD"] => {
                format!("{}\n", self.branch)
            }
            ["status", "--porcelain"] if self.dirty => " M protected.rs\n".into(),
            ["rev-parse", "HEAD"] => "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\n".into(),
            ["rev-list", "--count", _] => format!("{}\n", self.unmerged_commits),
            _ => String::new(),
        };
        Ok(GitOutput {
            success: true,
            stdout,
            stderr: String::new(),
        })
    }
}

struct FailingSessionWorktreeIo;

struct ConfinementIo {
    canonical: std::collections::BTreeMap<PathBuf, Option<PathBuf>>,
    canonical_after_remove: std::collections::BTreeMap<PathBuf, Option<PathBuf>>,
    occupied: bool,
    remove_calls: Arc<AtomicUsize>,
}

impl ConfinementIo {
    fn new(remove_calls: Arc<AtomicUsize>) -> Self {
        Self {
            canonical: std::collections::BTreeMap::new(),
            canonical_after_remove: std::collections::BTreeMap::new(),
            occupied: false,
            remove_calls,
        }
    }
}

impl SessionWorktreeIo for ConfinementIo {
    fn path_occupied(&self, _: &Path) -> bool {
        self.occupied
    }
    fn canonical_path(&self, path: &Path) -> Option<PathBuf> {
        let after_remove = (self.remove_calls.load(Ordering::SeqCst) > 0)
            .then(|| self.canonical_after_remove.get(path))
            .flatten();
        after_remove
            .or_else(|| self.canonical.get(path))
            .cloned()
            .unwrap_or_else(|| Some(path.into()))
    }
    fn is_repo_root(&self, _: &Path) -> bool {
        false
    }
    fn is_linked_worktree(&self, _: &Path) -> bool {
        false
    }
    fn build_session_tree(
        &self,
        _: &dyn GitRunner,
        _: &Path,
        _: &Path,
        _: &str,
        _: Option<&str>,
    ) -> anyhow::Result<()> {
        Ok(())
    }
    fn run_setup_command(&self, _: &Path, _: &str) -> anyhow::Result<()> {
        Ok(())
    }
    fn remove_session_tree(&self, _: &dyn GitRunner, _: &Path, _: bool) -> anyhow::Result<()> {
        self.remove_calls.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

impl SessionWorktreeIo for FailingSessionWorktreeIo {
    fn path_occupied(&self, _: &Path) -> bool {
        false
    }
    fn canonical_path(&self, path: &Path) -> Option<PathBuf> {
        Some(path.into())
    }
    fn is_repo_root(&self, _: &Path) -> bool {
        false
    }
    fn is_linked_worktree(&self, _: &Path) -> bool {
        false
    }
    fn build_session_tree(
        &self,
        _: &dyn GitRunner,
        _: &Path,
        _: &Path,
        _: &str,
        _: Option<&str>,
    ) -> anyhow::Result<()> {
        Ok(())
    }
    fn run_setup_command(&self, _: &Path, _: &str) -> anyhow::Result<()> {
        Ok(())
    }
    fn remove_session_tree(&self, _: &dyn GitRunner, _: &Path, _: bool) -> anyhow::Result<()> {
        Err(anyhow::anyhow!("injected remove failure"))
    }
}

impl SessionWorktreeIo for FakeSessionWorktreeIo {
    fn path_occupied(&self, _: &Path) -> bool {
        self.occupied
    }

    fn canonical_path(&self, path: &Path) -> Option<PathBuf> {
        Some(path.to_path_buf())
    }

    fn is_repo_root(&self, _: &Path) -> bool {
        false
    }

    fn is_linked_worktree(&self, _: &Path) -> bool {
        true
    }

    fn build_session_tree(
        &self,
        git: &dyn GitRunner,
        workspace_root: &Path,
        _: &Path,
        _: &str,
        _: Option<&str>,
    ) -> anyhow::Result<()> {
        self.build_calls.fetch_add(1, Ordering::SeqCst);
        let output = git.run(workspace_root, &["worktree", "add"])?;
        if output.success {
            Ok(())
        } else {
            Err(anyhow::anyhow!(
                "git worktree add failed: {}",
                output.stderr
            ))
        }
    }

    fn run_setup_command(&self, _: &Path, _: &str) -> anyhow::Result<()> {
        Ok(())
    }

    fn remove_session_tree(&self, _: &dyn GitRunner, _: &Path, _: bool) -> anyhow::Result<()> {
        Ok(())
    }
}

impl SessionWorktreeIo for SetupSessionWorktreeIo {
    fn path_occupied(&self, _: &Path) -> bool {
        false
    }

    fn canonical_path(&self, path: &Path) -> Option<PathBuf> {
        Some(path.to_path_buf())
    }

    fn is_repo_root(&self, _: &Path) -> bool {
        false
    }

    fn is_linked_worktree(&self, _: &Path) -> bool {
        true
    }

    fn build_session_tree(
        &self,
        _: &dyn GitRunner,
        _: &Path,
        _: &Path,
        _: &str,
        _: Option<&str>,
    ) -> anyhow::Result<()> {
        Ok(())
    }

    fn run_setup_command(&self, session_root: &Path, command: &str) -> anyhow::Result<()> {
        self.calls
            .lock()
            .unwrap()
            .push((session_root.to_path_buf(), command.to_owned()));
        if let Some(runtime) = self
            .runtime
            .lock()
            .unwrap()
            .as_ref()
            .and_then(std::sync::Weak::upgrade)
            && runtime.try_lock().is_ok()
        {
            self.observed_unlocked.store(true, Ordering::SeqCst);
            if let Some(after_command) = self.after_command {
                after_command(&runtime);
            }
        }
        if self.fail_on.as_deref() == Some(command) {
            Err(anyhow::anyhow!("injected setup failure"))
        } else {
            Ok(())
        }
    }

    fn remove_session_tree(&self, _: &dyn GitRunner, _: &Path, _: bool) -> anyhow::Result<()> {
        Ok(())
    }
}

#[test]
fn specialized_worktree_fakes_keep_their_noop_contracts_explicit() {
    let session_root = Path::new("session");
    let remove_calls = Arc::new(AtomicUsize::new(0));
    let orphan = OrphanSessionWorktreeIo {
        entries: Vec::new(),
        linked: false,
        remove_calls: Arc::clone(&remove_calls),
    };
    orphan.run_setup_command(session_root, "ignored").unwrap();

    let confinement = ConfinementIo::new(Arc::clone(&remove_calls));
    confinement
        .run_setup_command(session_root, "ignored")
        .unwrap();
    FailingSessionWorktreeIo
        .run_setup_command(session_root, "ignored")
        .unwrap();

    let fake = FakeSessionWorktreeIo {
        occupied: false,
        build_calls: Arc::new(AtomicUsize::new(0)),
    };
    fake.run_setup_command(session_root, "ignored").unwrap();

    let setup = SetupSessionWorktreeIo {
        calls: Arc::new(Mutex::new(Vec::new())),
        fail_on: None,
        after_command: None,
        runtime: Arc::new(Mutex::new(None)),
        observed_unlocked: Arc::new(std::sync::atomic::AtomicBool::new(false)),
    };
    assert_eq!(
        setup.canonical_path(session_root),
        Some(session_root.into())
    );
    assert!(setup.is_linked_worktree(session_root));
    setup
        .remove_session_tree(&FakeSessionGit::ok(), session_root, false)
        .unwrap();
}

#[test]
fn create_step_extractors_distinguish_completed_steps() {
    let reply = SessionReply {
        operation_id: String::new(),
        revision: 0,
        body: Value::Null,
    };
    assert!(pending_create(SessionCreateStep::Done(reply.clone())).is_none());
    assert!(pending_initialize(SessionCreateCompletion::Done(reply)).is_none());
}

struct BranchExistsGit;

/// Git's answer for a nested directory whose `.git` entry is a repository,
/// which is what every fake repository of a Multi-Repo fixture is unless a test
/// says otherwise.
fn nested_repository_probe_output(args: &[&str]) -> Option<GitOutput> {
    (args == usagi_core::infrastructure::git::NESTED_REPOSITORY_PROBE).then(|| GitOutput {
        success: true,
        stdout: ".git\n".into(),
        stderr: String::new(),
    })
}

const BRANCH_TIP: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
const WORKSPACE_HEAD: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

fn teardown_ref_output(args: &[&str]) -> Option<GitOutput> {
    matches!(args, ["show-ref", "--verify", "--hash", "--", _, "HEAD"]).then(|| GitOutput {
        success: true,
        stdout: format!("{BRANCH_TIP}\n{WORKSPACE_HEAD}\n"),
        stderr: String::new(),
    })
}

fn checkout_validation_output(args: &[&str]) -> Option<GitOutput> {
    if let Some(probe) = nested_repository_probe_output(args).or_else(|| teardown_ref_output(args))
    {
        return Some(probe);
    }
    if matches!(
        args,
        ["rev-parse", "--verify", "--end-of-options", expression]
            if expression.ends_with("^{commit}")
    ) {
        return Some(GitOutput {
            success: true,
            stdout: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
            stderr: String::new(),
        });
    }
    (args.first() == Some(&"ls-tree")).then(|| GitOutput {
        success: true,
        stdout: String::new(),
        stderr: String::new(),
    })
}

impl GitRunner for BranchExistsGit {
    fn run(&self, _: &Path, args: &[&str]) -> anyhow::Result<GitOutput> {
        if let Some(output) = checkout_validation_output(args) {
            return Ok(output);
        }
        Ok(GitOutput {
            success: false,
            stdout: String::new(),
            stderr: "fatal: a branch named 'usagi/one' already exists".into(),
        })
    }
}

struct WorkspaceExistsGit;
impl GitRunner for WorkspaceExistsGit {
    fn run(&self, _: &Path, args: &[&str]) -> anyhow::Result<GitOutput> {
        if let Some(output) = checkout_validation_output(args) {
            return Ok(output);
        }
        if matches!(args, ["branch", "--", ..] | ["branch", "-D", "--", ..])
            || matches!(args, ["worktree", "list", "--porcelain"])
        {
            return Ok(GitOutput {
                success: true,
                stdout: String::new(),
                stderr: String::new(),
            });
        }
        Ok(GitOutput {
            success: false,
            stdout: String::new(),
            stderr: "fatal: '/repo/.usagi/sessions/one' already exists".into(),
        })
    }
}
// Successful fake checkout must materialize the directory: the real IO adapter
// now prepares artifacts in the worktree before reporting creation complete.
fn materialize_fake_worktree(args: &[&str], success: bool) -> anyhow::Result<()> {
    if success && let ["worktree", "add", "--no-checkout", "--", destination, _] = args {
        std::fs::create_dir_all(destination)?;
    }
    Ok(())
}

impl GitRunner for FakeSessionGit {
    fn run(&self, _: &Path, args: &[&str]) -> anyhow::Result<GitOutput> {
        materialize_fake_worktree(args, self.0)?;
        if let Some(output) = checkout_validation_output(args) {
            return Ok(output);
        }
        Ok(GitOutput {
            success: self.0,
            stdout: String::new(),
            stderr: if self.0 { "" } else { "no" }.into(),
        })
    }
}

enum ScriptedGitResult {
    Output {
        success: bool,
        stdout: &'static str,
        stderr: &'static str,
    },
    Error,
}

struct ScriptedGit {
    results: Mutex<std::collections::VecDeque<ScriptedGitResult>>,
}

impl ScriptedGit {
    fn new(results: impl IntoIterator<Item = ScriptedGitResult>) -> Self {
        Self {
            results: Mutex::new(results.into_iter().collect()),
        }
    }
}

impl GitRunner for ScriptedGit {
    fn run(&self, _: &Path, args: &[&str]) -> anyhow::Result<GitOutput> {
        if let Some(output) = checkout_validation_output(args) {
            return Ok(output);
        }
        match self.results.lock().unwrap().pop_front().unwrap() {
            ScriptedGitResult::Output {
                success,
                stdout,
                stderr,
            } => {
                materialize_fake_worktree(args, success)?;
                Ok(GitOutput {
                    success,
                    stdout: stdout.into(),
                    stderr: stderr.into(),
                })
            }
            ScriptedGitResult::Error => Err(anyhow::anyhow!("injected Git IO failure")),
        }
    }
}

struct CountingGit {
    calls: Arc<AtomicUsize>,
}

struct OutcomeGit {
    succeeds: bool,
    calls: Arc<AtomicUsize>,
}

type GitCall = (PathBuf, Vec<String>);
type RecordingCalls = Arc<Mutex<Vec<GitCall>>>;

struct RecordingGit {
    calls: RecordingCalls,
}
impl RecordingGit {
    fn new() -> Self {
        Self {
            calls: Arc::new(Mutex::new(Vec::new())),
        }
    }
}
impl GitRunner for RecordingGit {
    fn run(&self, repo: &Path, args: &[&str]) -> anyhow::Result<GitOutput> {
        // The probe only decides where Git may run; `calls` lists what ran.
        if let Some(probe) = nested_repository_probe_output(args) {
            return Ok(probe);
        }
        materialize_fake_worktree(args, true)?;
        self.calls.lock().unwrap().push((
            repo.into(),
            args.iter().map(|arg| (*arg).to_owned()).collect(),
        ));
        Ok(checkout_validation_output(args).unwrap_or(GitOutput {
            success: true,
            stdout: String::new(),
            stderr: String::new(),
        }))
    }
}
impl GitRunner for CountingGit {
    fn run(&self, _: &Path, args: &[&str]) -> anyhow::Result<GitOutput> {
        materialize_fake_worktree(args, true)?;
        self.calls.fetch_add(1, Ordering::SeqCst);
        if let Some(output) = checkout_validation_output(args) {
            return Ok(output);
        }
        Ok(GitOutput {
            success: true,
            stdout: String::new(),
            stderr: String::new(),
        })
    }
}
impl GitRunner for OutcomeGit {
    fn run(&self, _: &Path, args: &[&str]) -> anyhow::Result<GitOutput> {
        materialize_fake_worktree(args, self.succeeds)?;
        self.calls.fetch_add(1, Ordering::SeqCst);
        if let Some(output) = checkout_validation_output(args) {
            return Ok(output);
        }
        Ok(GitOutput {
            success: self.succeeds,
            stdout: String::new(),
            stderr: "injected effect failure".into(),
        })
    }
}
/// A teardown that always refuses, standing in for a worktree Git will not
/// remove (dirty, busy, or permission-denied).
struct FailingTeardown;
impl TeardownEffect for FailingTeardown {
    fn tear_down(&self, _: &PendingTeardown) -> Result<(), String> {
        Err("fatal: 'one' contains modified or untracked files".into())
    }
}

// Single-workspace fixtures place their state directly under the data home.
fn open_fixture_runtime(
    candidate_repo_root: PathBuf,
    state_dir: &Path,
    generation: DaemonGeneration,
    git: impl GitRunner + Send + 'static,
    io: impl SessionWorktreeIo + Send + Sync + 'static,
) -> Result<SessionRuntime, SessionRuntimeError> {
    SessionRuntime::open_at(
        candidate_repo_root,
        FileSessionLifecycle::new(state_dir),
        state_dir.parent().expect("fixture data home"),
        generation,
        git,
        io,
    )
}

fn fixture_state_path(runtime: &SessionRuntime) -> PathBuf {
    DaemonLifecycleStore::new(&runtime.data_home.join("daemon")).state_path()
}

fn runtime(git: FakeSessionGit) -> (TempDir, SessionRuntime) {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir(tmp.path().join(".git")).unwrap();
    let runtime = open_fixture_runtime(
        tmp.path().to_path_buf(),
        &tmp.path().join("daemon"),
        DaemonGeneration::new(),
        git,
        SystemSessionWorktreeIo::unreported(),
    )
    .unwrap();
    (tmp, runtime)
}

fn write_linked_worktree_marker(repo_root: &Path, session_root: &Path) {
    let name = session_root.file_name().unwrap().to_string_lossy();
    let git_dir = repo_root.join(".git").join("worktrees").join(name.as_ref());
    std::fs::create_dir_all(&git_dir).unwrap();
    let marker = session_root.join(".git");
    std::fs::write(&marker, format!("gitdir: {}\n", git_dir.display())).unwrap();
    std::fs::write(git_dir.join("commondir"), "../..\n").unwrap();
    std::fs::write(git_dir.join("gitdir"), format!("{}\n", marker.display())).unwrap();
}

// Most removal fixtures have no provider-verified merged head.
fn perform_remove(
    runtime: &Mutex<SessionRuntime>,
    teardown: &TeardownSignal,
    operation_id: &str,
    payload: &Value,
) -> Result<SessionReply, SessionRuntimeError> {
    perform_remove_with_merged_head(runtime, teardown, operation_id, payload, None)
}

fn operation() -> String {
    OperationId::new().to_string()
}

fn confined_teardown() -> PendingTeardown {
    PendingTeardown {
        session_id: SessionId::new(),
        operation_id: OperationId::new(),
        name: "one".into(),
        repository_root: PathBuf::from("/repo"),
        data_home: PathBuf::from("/data"),
        session_container: PathBuf::from("/repo/.usagi/sessions"),
        session_root: PathBuf::from("/repo/.usagi/sessions/one"),
        force: false,
        delete_branch: false,
        branch_scope: SessionBranchScope::SessionOnly,
        branch_name: None,
        force_delete_branch: false,
        merged_head_oid: None,
    }
}

#[test]
fn a_branch_preserving_teardown_skips_git_branch_deletion() {
    assert_eq!(
        delete_teardown_branch(
            &FakeSessionGit::ok(),
            &SystemSessionWorktreeIo::unreported(),
            &confined_teardown(),
        ),
        Ok(())
    );
}

#[test]
fn registration_recovery_rechecks_confinement_after_physical_removal() {
    for (changed, resolved, reason) in [
        ("/repo/.usagi/sessions/one", Some("/outside"), "outside"),
        ("/repo/.usagi/sessions", Some("/outside"), "symlinked"),
        ("/data", None, "data home"),
    ] {
        let removed = Arc::new(AtomicUsize::new(0));
        let mut io = ConfinementIo::new(Arc::clone(&removed));
        io.occupied = true;
        io.canonical_after_remove
            .insert(changed.into(), resolved.map(PathBuf::from));
        let git = RecordingGit::new();
        let calls = Arc::clone(&git.calls);
        let error = WorktreeTeardown::new(git, io)
            .tear_down(&confined_teardown())
            .unwrap_err();
        assert!(error.contains(reason), "{error}");
        assert_eq!(removed.load(Ordering::SeqCst), 1);
        assert!(calls.lock().unwrap().is_empty());
    }
}

#[test]
fn a_stored_conventional_branch_is_deleted_only_once() {
    let git = RecordingGit::new();
    let calls = Arc::clone(&git.calls);
    let mut teardown = confined_teardown();
    teardown.delete_branch = true;
    teardown.branch_name = Some("usagi/one".into());

    delete_teardown_branch(&git, &SystemSessionWorktreeIo::unreported(), &teardown).unwrap();

    let calls = calls.lock().unwrap();
    assert_eq!(calls.len(), 3);
    assert!(calls.iter().all(|(repo, _)| repo == Path::new("/repo")));
    assert_eq!(
        calls[0].1,
        [
            "show-ref",
            "--verify",
            "--hash",
            "--",
            "refs/heads/usagi/one",
            "HEAD"
        ]
    );
    assert_eq!(
        calls[1].1,
        ["merge-base", "--is-ancestor", BRANCH_TIP, WORKSPACE_HEAD]
    );
    assert_eq!(calls[2].1, ["branch", "-d", "--", "usagi/one"]);
}

#[test]
fn an_exact_merged_pr_head_force_deletes_only_that_squash_merged_branch() {
    struct HeadRecordingGit {
        head: String,
        calls: Arc<Mutex<Vec<Vec<String>>>>,
    }
    impl GitRunner for HeadRecordingGit {
        fn run(&self, _: &Path, args: &[&str]) -> anyhow::Result<GitOutput> {
            self.calls
                .lock()
                .unwrap()
                .push(args.iter().map(|arg| (*arg).to_owned()).collect());
            if let Some(output) = teardown_ref_output(args) {
                return Ok(output);
            }
            Ok(GitOutput {
                success: true,
                stdout: if args.first() == Some(&"rev-parse") {
                    self.head.clone()
                } else {
                    String::new()
                },
                stderr: String::new(),
            })
        }
    }

    for (head, expected_flag) in [("a".repeat(40), "-D"), ("b".repeat(40), "-d")] {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let mut teardown = confined_teardown();
        teardown.delete_branch = true;
        teardown.merged_head_oid = Some("a".repeat(40));
        delete_teardown_branch(
            &HeadRecordingGit {
                head,
                calls: Arc::clone(&calls),
            },
            &SystemSessionWorktreeIo::unreported(),
            &teardown,
        )
        .unwrap();
        assert!(
            calls
                .lock()
                .unwrap()
                .iter()
                .any(|args| { args == &["branch", expected_flag, "--", "usagi/one"] })
        );
        assert_eq!(
            calls.lock().unwrap()[0],
            ["rev-parse", "--verify", "refs/heads/usagi/one"]
        );
    }
}

#[test]
fn merged_pr_head_is_durable_across_teardown_worker_handoff() {
    let (tmp, rt) = runtime(FakeSessionGit::ok());
    let runtime = Arc::new(Mutex::new(rt));
    perform_create(
        &runtime,
        &FakeSessionGit::ok(),
        &operation(),
        &json!({"name":"one"}),
    )
    .unwrap();
    let signal = TeardownSignal::new();
    let head = "a".repeat(40);
    perform_remove_with_merged_head(
        &runtime,
        &signal,
        &operation(),
        &json!({"name":"one"}),
        Some(head.clone()),
    )
    .unwrap();

    let pending = runtime.lock().unwrap().pending_teardowns().unwrap();
    assert_eq!(
        pending[0].branch_scope,
        SessionBranchScope::IncludeTemporary
    );
    assert_eq!(pending[0].merged_head_oid.as_deref(), Some(head.as_str()));
    let reopened = open_fixture_runtime(
        tmp.path().to_path_buf(),
        &tmp.path().join("daemon"),
        DaemonGeneration::new(),
        FakeSessionGit::ok(),
        SystemSessionWorktreeIo::unreported(),
    )
    .unwrap();
    let state = reopened.state().unwrap();
    assert_eq!(
        state.sessions[0]
            .delete_plan
            .as_ref()
            .unwrap()
            .merged_head_oid
            .as_deref(),
        Some(head.as_str())
    );
}

#[test]
fn removal_identity_treats_a_missing_branch_as_absent_and_rejects_unknown_names() {
    let (_tmp, rt) = runtime(FakeSessionGit::fail());
    let runtime = Arc::new(Mutex::new(rt));
    perform_create(
        &runtime,
        &FakeSessionGit::ok(),
        &operation(),
        &json!({"name":"one"}),
    )
    .unwrap();
    let mut runtime = runtime.lock().unwrap();
    let session_id = runtime.session_id("one").unwrap();
    assert_eq!(runtime.removal_identity("one").unwrap(), (session_id, None));
    assert_eq!(
        runtime.removal_identity("missing"),
        Err(SessionRuntimeError::UnknownSession)
    );
    let before = runtime.state().unwrap();
    runtime.git = SharedGit(Arc::new(Mutex::new(Box::new(ScriptedGit::new([
        ScriptedGitResult::Error,
    ])))));
    assert_eq!(
        runtime.removal_identity("one"),
        Err(SessionRuntimeError::Storage)
    );
    assert_eq!(runtime.state().unwrap(), before);
}

#[test]
fn session_runtime_fake_git_contract() {
    let tmp = tempfile::tempdir().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let mut runtime = open_fixture_runtime(
        tmp.path().join("repository"),
        &tmp.path().join("daemon"),
        DaemonGeneration::new(),
        FakeSessionGit::fail(),
        FakeSessionWorktreeIo {
            occupied: false,
            build_calls: Arc::clone(&calls),
        },
    )
    .unwrap();

    let error = runtime
        .handle(SessionAction::Create, &operation(), &json!({"name": "one"}))
        .unwrap_err();

    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        error,
        SessionRuntimeError::SessionWorkspaceCreationFailed {
            name: "one".into(),
            detail: "no".into(),
        }
    );
}

#[test]
fn session_runtime_fake_fs_contract() {
    let tmp = tempfile::tempdir().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let mut runtime = open_fixture_runtime(
        tmp.path().join("repository"),
        &tmp.path().join("daemon"),
        DaemonGeneration::new(),
        FakeSessionGit::ok(),
        FakeSessionWorktreeIo {
            occupied: true,
            build_calls: Arc::clone(&calls),
        },
    )
    .unwrap();

    let error = runtime
        .handle(
            SessionAction::Create,
            &operation(),
            &json!({"name": "occupied"}),
        )
        .unwrap_err();
    assert!(matches!(
        error,
        SessionRuntimeError::OrphanRecoveryBlocked(_)
    ));
    let row = &runtime.snapshot().unwrap()["sessions"][0];
    assert_eq!(row["name"], "occupied");
    assert_eq!(row["lifecycle"], "failed");
    assert_eq!(row["failure"]["stage"], "integrity");
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[test]
fn startup_adopts_a_clean_merged_orphan_and_safe_remove_deletes_actual_branch() {
    let tmp = tempfile::tempdir().unwrap();
    let remove_calls = Arc::new(AtomicUsize::new(0));
    let git_calls = Arc::new(Mutex::new(Vec::new()));
    let mut runtime = open_fixture_runtime(
        tmp.path().join("repository"),
        &tmp.path().join("daemon"),
        DaemonGeneration::new(),
        OrphanGit {
            branch: "usagi/retained-work",
            dirty: false,
            unmerged_commits: 0,
            calls: Arc::clone(&git_calls),
        },
        OrphanSessionWorktreeIo {
            entries: vec!["review".into()],
            linked: true,
            remove_calls: Arc::clone(&remove_calls),
        },
    )
    .unwrap();

    let coverage_path = Path::new("/coverage/orphan");
    assert_eq!(
        runtime.io.canonical_path(coverage_path),
        Some(coverage_path.into())
    );
    runtime
        .io
        .build_session_tree(
            &runtime.git,
            coverage_path,
            coverage_path,
            "usagi/coverage",
            None,
        )
        .unwrap();

    let row = &runtime.snapshot().unwrap()["sessions"][0];
    assert_eq!(row["name"], "review");
    assert_eq!(row["lifecycle"], "failed");
    assert_eq!(row["failure"]["stage"], "integrity");
    assert_eq!(
        row["failure"]["summary"],
        "orphan session \"review\": branch=usagi/retained-work, dirty=false, unmerged_commits=0; safe cleanup is available"
    );
    assert_eq!(
        runtime.session_id("review"),
        Err(SessionRuntimeError::UnknownSession),
        "adoption must not make the orphan attachable"
    );

    let removed = runtime
        .handle(
            SessionAction::Remove,
            &operation(),
            &json!({"name":"review"}),
        )
        .unwrap();
    assert_eq!(
        removed.body["sessions"].as_array().unwrap().as_slice(),
        [] as [serde_json::Value; 0]
    );
    assert_eq!(remove_calls.load(Ordering::SeqCst), 1);
    let calls = git_calls.lock().unwrap();
    assert!(
        calls
            .iter()
            .any(|args| { args == &["branch", "-d", "--", "usagi/retained-work"] })
    );
    assert!(
        calls
            .iter()
            .any(|args| args == &["branch", "-d", "--", "usagi/review"])
    );
}

#[test]
fn a_manually_removed_orphan_is_safe_to_forget() {
    let (_tmp, runtime) = runtime(FakeSessionGit::ok());

    let diagnosis = runtime.inspect_orphan("gone");

    assert!(diagnosis.safe_to_remove());
    assert_eq!(
        diagnosis.summary("gone"),
        "orphan session \"gone\" no longer has a worktree; cleanup can remove its stale lifecycle row"
    );
}

#[test]
fn a_detached_or_outside_namespace_orphan_requires_manual_recovery() {
    let diagnosis = OrphanDiagnosis {
        branch: None,
        dirty: Some(false),
        unmerged_commits: Some(0),
        path_present: true,
        linked_worktree: true,
    };

    assert!(!diagnosis.safe_to_remove());
    assert_eq!(
        diagnosis.summary("detached"),
        "orphan session \"detached\": branch=unknown, dirty=false, unmerged_commits=0; cleanup blocked: the checked-out branch is detached or outside the usagi/ namespace"
    );
}

#[test]
fn dirty_or_unmerged_orphans_refuse_ordinary_force_with_guidance() {
    for (dirty, unmerged_commits, expected) in [
        (true, 0, "commit or stash local changes first"),
        (false, 3, "preserve the branch and open/merge a PR first"),
    ] {
        let tmp = tempfile::tempdir().unwrap();
        let remove_calls = Arc::new(AtomicUsize::new(0));
        let mut runtime = open_fixture_runtime(
            tmp.path().join("repository"),
            &tmp.path().join("daemon"),
            DaemonGeneration::new(),
            OrphanGit {
                branch: "usagi/protected-work",
                dirty,
                unmerged_commits,
                calls: Arc::new(Mutex::new(Vec::new())),
            },
            OrphanSessionWorktreeIo {
                entries: vec!["review".into()],
                linked: true,
                remove_calls: Arc::clone(&remove_calls),
            },
        )
        .unwrap();

        let error = runtime
            .handle(
                SessionAction::Remove,
                &operation(),
                &json!({
                    "name":"review",
                    "force":true
                }),
            )
            .unwrap_err();
        let message = error.safe_message();
        assert!(message.contains(expected), "{message}");
        assert!(message.contains(&format!("unmerged_commits={unmerged_commits}")));
        assert_eq!(remove_calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            runtime.snapshot().unwrap()["sessions"][0]["lifecycle"],
            "failed"
        );
    }
}

#[test]
fn hiding_untracked_files_cannot_make_an_orphan_safe_to_remove() {
    use crate::infrastructure::session_worktree::SystemGit;
    use usagi_core::infrastructure::git::observe_workspace;

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap().join("repo");
    std::fs::create_dir(&root).unwrap();
    for args in [
        &["init", "-q", "-b", "main"][..],
        &["config", "--local", "status.showUntrackedFiles", "no"],
        &["config", "user.name", "Test"],
        &["config", "user.email", "test@example.com"],
        &["commit", "--allow-empty", "--no-gpg-sign", "-qm", "initial"],
    ] {
        let output = SystemGit.run(&root, args).unwrap();
        assert!(output.success, "git {args:?}: {}", output.stderr);
    }
    let io = SystemSessionWorktreeIo::unreported();
    let session = root.join(".usagi/sessions/review");
    io.build_session_tree(&SystemGit, &root, &session, "usagi/review", None)
        .unwrap();
    let check_dirty = |dirty| {
        let status = observe_worktree_status(&SystemGit, session.clone(), "main").unwrap();
        assert_eq!(status.dirty, dirty);
        let inventory = observe_workspace(&SystemGit, &root).unwrap();
        let worktree = inventory[0]
            .worktrees
            .iter()
            .find(|w| w.path == session)
            .unwrap();
        assert_eq!(worktree.dirty, dirty);
    };
    std::fs::write(session.join("artifacts/ignored"), "generated").unwrap();
    check_dirty(false);
    let runtime = Mutex::new(
        open_fixture_runtime(
            root.clone(),
            &tmp.path().join("daemon"),
            DaemonGeneration::new(),
            SystemGit,
            io,
        )
        .unwrap(),
    );

    // The orphan was clean at startup. Removal must check again.
    let note = session.join("note.txt");
    std::fs::write(&note, "local draft").unwrap();
    let error = perform_remove(
        &runtime,
        &TeardownSignal::new(),
        &operation(),
        &json!({"name":"review", "force":true}),
    )
    .unwrap_err();
    assert!(error.safe_message().contains("dirty=true"));
    let pending = runtime.lock().unwrap().pending_teardowns().unwrap();
    assert_eq!(pending, [] as [PendingTeardown; 0]);
    assert_eq!(std::fs::read_to_string(note).unwrap(), "local draft");
    check_dirty(true);
}

#[test]
fn explicit_orphan_purge_removes_unregistered_files_and_unmerged_work() {
    for linked in [false, true] {
        let tmp = tempfile::tempdir().unwrap();
        let remove_calls = Arc::new(AtomicUsize::new(0));
        let git_calls = Arc::new(Mutex::new(Vec::new()));
        let mut runtime = open_fixture_runtime(
            tmp.path().join("repository"),
            &tmp.path().join("daemon"),
            DaemonGeneration::new(),
            OrphanGit {
                branch: "usagi/protected-work",
                dirty: true,
                unmerged_commits: 3,
                calls: Arc::clone(&git_calls),
            },
            OrphanSessionWorktreeIo {
                entries: vec!["review".into()],
                linked,
                remove_calls: Arc::clone(&remove_calls),
            },
        )
        .unwrap();

        let removed = runtime
            .handle(
                SessionAction::Remove,
                &operation(),
                &json!({
                    "name":"review",
                    "force":true,
                    "purge_orphan":true
                }),
            )
            .unwrap();

        assert_eq!(
            removed.body["sessions"].as_array().unwrap().as_slice(),
            [] as [serde_json::Value; 0]
        );
        assert_eq!(remove_calls.load(Ordering::SeqCst), 1);
        let calls = git_calls.lock().unwrap();
        assert!(
            calls
                .iter()
                .any(|args| { args == &["branch", "-D", "--", "usagi/review"] })
        );
        if linked {
            assert!(
                calls
                    .iter()
                    .any(|args| { args == &["branch", "-D", "--", "usagi/protected-work"] })
            );
        }
    }
}

#[test]
fn a_failed_branchless_purge_preserves_orphan_protection_without_reusing_consent() {
    let (temp, mut runtime) = runtime(FakeSessionGit::ok());
    let path = temp.path().join(".usagi/sessions/review");
    std::fs::create_dir_all(&path).unwrap();
    runtime.reconcile_orphan_worktrees().unwrap();
    let purge = json!({"name":"review","force":true,"purge_orphan":true});
    runtime
        .begin_remove(RemoveKind::Requested, &operation(), &purge, None)
        .unwrap();
    let pending = runtime.pending_teardowns().unwrap().pop().unwrap();
    assert!(pending.branch_name.is_none());
    // The integrity failure is cleared while this orphan is Deleting.
    // A fresh operation ID must still return the original admission.
    let again = runtime
        .handle(SessionAction::Remove, &operation(), &purge)
        .unwrap();
    assert_eq!(again.operation_id, pending.operation_id.to_string());
    assert_eq!(
        runtime.pending_teardowns().unwrap(),
        std::slice::from_ref(&pending)
    );
    assert!(matches!(
        runtime.finish_teardown(&pending, Err("busy".into())),
        Err(SessionRuntimeError::DurableFailure(_))
    ));
    drop(runtime);

    let mut restored = open_fixture_runtime(
        temp.path().to_owned(),
        &temp.path().join("daemon"),
        DaemonGeneration::new(),
        FakeSessionGit::ok(),
        SystemSessionWorktreeIo::unreported(),
    )
    .unwrap();
    assert!(matches!(
        restored.handle(
            SessionAction::Remove,
            &operation(),
            &json!({"name":"review", "force":true})
        ),
        Err(SessionRuntimeError::OrphanRecoveryBlocked(_))
    ));
    assert!(path.exists());
    restored
        .handle(SessionAction::Remove, &operation(), &purge)
        .unwrap();
    assert!(!path.exists());
}

#[test]
fn legacy_orphan_retries_only_recover_branches_in_the_session_namespace() {
    let (_temp, runtime) = runtime(FakeSessionGit::ok());
    let mut session = ManagedSession::adopt_orphan(
        "review".into(),
        Failure {
            stage: FailureStage::Delete,
            summary: "busy".into(),
        },
        Utc::now(),
    );
    assert_eq!(removal_target(&session), SessionRemovalTarget::Managed);
    for branch in ["usagi/retained", "feature/unrelated"] {
        session.delete_plan = Some(
            serde_json::from_value(json!({
                "targets":["review"], "force":false, "delete_branch":true, "branch_name":branch
            }))
            .unwrap(),
        );
        assert_eq!(removal_target(&session), SessionRemovalTarget::Orphan);
        let result = runtime.orphan_branch_for_remove(&session, true, None);
        if branch == "usagi/retained" {
            assert_eq!(result.unwrap().as_deref(), Some(branch));
        } else {
            assert!(matches!(
                result,
                Err(SessionRuntimeError::OrphanRecoveryBlocked(_))
            ));
        }
    }
}

#[test]
fn explicit_orphan_purge_rejects_a_registered_session() {
    let (_tmp, mut runtime) = runtime(FakeSessionGit::ok());
    runtime
        .handle(SessionAction::Create, &operation(), &json!({"name":"one"}))
        .unwrap();

    let error = runtime
        .handle(
            SessionAction::Remove,
            &operation(),
            &json!({
                "name":"one",
                "force":true,
                "purge_orphan":true
            }),
        )
        .unwrap_err();

    assert_eq!(error, SessionRuntimeError::InvalidRequest);
    assert_eq!(runtime.snapshot().unwrap()["sessions"][0]["name"], "one");
}

#[test]
fn create_lists_overview_and_removes_a_durable_session() {
    let (_tmp, mut runtime) = runtime(FakeSessionGit::ok());
    // An empty workspace has nothing only its owner can finish, so it may be
    // given back; a session mid-teardown is exactly such work.
    assert!(!runtime.has_unfinished_work().unwrap());
    let created = runtime
        .handle(SessionAction::Create, &operation(), &json!({"name":"one"}))
        .unwrap();
    assert_eq!(created.body["sessions"].as_array().unwrap().len(), 1);
    assert!(!runtime.has_unfinished_work().unwrap());
    let list = runtime
        .handle(SessionAction::List, "read", &json!({}))
        .unwrap();
    assert_eq!(list.revision, created.revision);
    let overview = runtime
        .handle(SessionAction::Overview, "read", &json!({}))
        .unwrap();
    assert_eq!(overview.body, list.body);
    let removed = runtime
        .handle(SessionAction::Remove, &operation(), &json!({"name":"one"}))
        .unwrap();
    assert_eq!(
        removed.body["sessions"].as_array().unwrap().as_slice(),
        [] as [serde_json::Value; 0]
    );
}

#[test]
fn creates_a_single_character_session_name() {
    let (_tmp, mut runtime) = runtime(FakeSessionGit::ok());

    let created = runtime
        .handle(SessionAction::Create, &operation(), &json!({"name":"a"}))
        .unwrap();

    assert_eq!(created.body["sessions"][0]["name"], "a");
    assert_eq!(created.body["sessions"][0]["lifecycle"], "available");
}

#[test]
fn session_base_ref_accepts_only_fully_qualified_branch_refs() {
    assert_eq!(session_base_ref(&json!({})).unwrap(), None);
    assert_eq!(
        session_base_ref(&json!({"base_ref":"refs/heads/main"})).unwrap(),
        Some("refs/heads/main".into())
    );
    assert_eq!(
        session_base_ref(&json!({"base_ref":"refs/remotes/origin/main"})).unwrap(),
        Some("refs/remotes/origin/main".into())
    );
    for invalid in [
        "main",
        "refs/tags/v1",
        "refs/heads/../main",
        "refs/heads/main^{tree}",
        "refs/remotes/origin/main ",
    ] {
        assert_eq!(
            session_base_ref(&json!({"base_ref":invalid})),
            Err(SessionRuntimeError::InvalidRequest)
        );
    }
    assert_eq!(
        create_semantic_key(CreateOrigin::Direct, "one", None, None, None, None, None),
        "create:one"
    );
    assert_ne!(
        create_semantic_key(
            CreateOrigin::Direct,
            "one",
            None,
            None,
            None,
            None,
            Some("refs/heads/main")
        ),
        create_semantic_key(
            CreateOrigin::Direct,
            "one",
            None,
            None,
            None,
            None,
            Some("refs/remotes/origin/main")
        )
    );
}
#[test]
fn rejects_invalid_requests_duplicates_missing_sessions_and_git_failures() {
    let (_tmp, mut runtime) = runtime(FakeSessionGit::fail());
    assert_eq!(
        runtime
            .handle(SessionAction::Create, "bad", &json!({"name":"one"}))
            .unwrap_err(),
        SessionRuntimeError::InvalidOperation
    );
    assert_eq!(
        runtime
            .handle(
                SessionAction::Create,
                &operation(),
                &json!({"name":"../bad"})
            )
            .unwrap_err(),
        SessionRuntimeError::InvalidRequest
    );
    assert_eq!(
        runtime
            .handle(SessionAction::Remove, &operation(), &json!({"name":"none"}))
            .unwrap_err(),
        SessionRuntimeError::UnknownSession
    );
    assert_eq!(
        runtime
            .handle(SessionAction::Create, &operation(), &json!({"name":"one"}))
            .unwrap_err(),
        SessionRuntimeError::SessionWorkspaceCreationFailed {
            name: "one".into(),
            detail: "git worktree branch creation failed: no".into(),
        }
    );
    assert_eq!(
        runtime
            .handle(SessionAction::Prompt, &operation(), &json!({}))
            .unwrap_err(),
        SessionRuntimeError::InvalidRequest
    );
}

#[test]
fn role_errors_preserve_their_derived_value_contract() {
    let errors = [
        SessionRuntimeError::RoleConflict(
            Some(RoleId::new("coder").unwrap()),
            Some(RoleId::new("reviewer").unwrap()),
        ),
        SessionRuntimeError::InvalidRole("invalid role".into()),
    ];

    for error in errors {
        let cloned = error.clone();
        assert_eq!(cloned, error);
        assert_eq!(format!("{cloned:?}"), format!("{error:?}"));
        assert_ne!(error.safe_message(), "");
    }
}

#[test]
fn reports_a_reusable_session_name_when_its_branch_already_exists() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir(tmp.path().join(".git")).unwrap();
    let mut runtime = open_fixture_runtime(
        tmp.path().to_path_buf(),
        &tmp.path().join("daemon"),
        DaemonGeneration::new(),
        BranchExistsGit,
        SystemSessionWorktreeIo::unreported(),
    )
    .unwrap();

    let error = runtime
        .handle(SessionAction::Create, &operation(), &json!({"name":"one"}))
        .unwrap_err();

    assert_eq!(
        error,
        SessionRuntimeError::SessionBranchExists("one".into())
    );
    assert_eq!(
        error.safe_message(),
        "cannot create session \"one\": branch usagi/one already exists; choose a different name or remove the stale branch"
    );
    // The failed reservation is projected so the client can see and remove
    // the name it still owns.
    let listed = runtime.snapshot().unwrap();
    let sessions = listed["sessions"].as_array().unwrap();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0]["name"], "one");
    assert_eq!(sessions[0]["lifecycle"], "failed");
    assert_eq!(sessions[0]["failure"]["summary"], error.safe_message());
    assert_eq!(
        runtime.state().unwrap().sessions[0]
            .failure
            .as_ref()
            .unwrap()
            .summary,
        error.safe_message()
    );
}

#[test]
fn reports_a_reusable_session_name_when_its_workspace_already_exists() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir(tmp.path().join(".git")).unwrap();
    let mut runtime = open_fixture_runtime(
        tmp.path().to_path_buf(),
        &tmp.path().join("daemon"),
        DaemonGeneration::new(),
        WorkspaceExistsGit,
        SystemSessionWorktreeIo::unreported(),
    )
    .unwrap();

    let error = runtime
        .handle(SessionAction::Create, &operation(), &json!({"name":"one"}))
        .unwrap_err();

    assert_eq!(
        error,
        SessionRuntimeError::SessionWorkspaceExists("one".into())
    );
    assert_eq!(
        error.safe_message(),
        "cannot create session \"one\": workspace already exists; choose a different name or remove the stale workspace"
    );
    // The failed reservation is projected so the client can see and remove
    // the name it still owns.
    let listed = runtime.snapshot().unwrap();
    let sessions = listed["sessions"].as_array().unwrap();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0]["name"], "one");
    assert_eq!(sessions[0]["lifecycle"], "failed");
    assert_eq!(sessions[0]["failure"]["summary"], error.safe_message());
    assert_eq!(
        runtime.state().unwrap().sessions[0]
            .failure
            .as_ref()
            .unwrap()
            .summary,
        error.safe_message()
    );
}

#[test]
fn lists_a_failed_session_but_refuses_to_resolve_it_then_removes_it_to_free_the_name() {
    let (_tmp, mut runtime) = runtime(FakeSessionGit::ok());
    runtime
        .handle(SessionAction::Create, &operation(), &json!({"name":"one"}))
        .unwrap();
    // Force the created session into the Failed lifecycle a real create
    // failure would leave behind: the name stays owned, but the row is not a
    // usable checkout.
    let mut state = runtime.state().unwrap();
    let revision = state.state_revision;
    state.sessions[0].lifecycle = SessionLifecycle::Failed;
    state.sessions[0].failure = Some(Failure {
        stage: FailureStage::Create,
        summary: "create failed".into(),
    });
    runtime.store.replace_if_revision(revision, &state).unwrap();

    // The failed row is projected with its lifecycle and failure summary.
    let listed = runtime.snapshot().unwrap();
    assert_eq!(listed["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(listed["sessions"][0]["name"], "one");
    assert_eq!(listed["sessions"][0]["lifecycle"], "failed");
    assert_eq!(listed["sessions"][0]["failure"]["summary"], "create failed");
    let observed = runtime.session_lifecycles().unwrap();
    assert_eq!(observed.len(), 1);
    assert_eq!(observed[0].session_id, state.sessions[0].session_id);
    assert_eq!(observed[0].name, "one");
    assert_eq!(observed[0].lifecycle, SessionLifecycle::Failed);
    assert_eq!(
        observed[0].failure.as_ref().unwrap().summary,
        "create failed"
    );
    assert_eq!(
        runtime.revision().unwrap(),
        listed["revision"].as_u64().unwrap()
    );

    // Scope resolution still refuses it: attach targets only Available.
    let workspace = state.workspace_id;
    let session_id = state.sessions[0].session_id;
    let worktree_id = state.sessions[0].worktree_id;
    assert_eq!(
        runtime
            .resolve_scope(workspace, session_id, worktree_id)
            .unwrap_err(),
        SessionRuntimeError::ScopeUnavailable
    );

    // Removing the failed row succeeds even though no worktree was created,
    // frees the name, and a same-name create then succeeds.
    let removed = runtime
        .handle(SessionAction::Remove, &operation(), &json!({"name":"one"}))
        .unwrap();
    assert_eq!(
        removed.body["sessions"].as_array().unwrap().as_slice(),
        [] as [serde_json::Value; 0]
    );
    let recreated = runtime
        .handle(SessionAction::Create, &operation(), &json!({"name":"one"}))
        .unwrap();
    assert_eq!(recreated.body["sessions"][0]["name"], "one");
    assert_eq!(recreated.body["sessions"][0]["lifecycle"], "available");
}

#[test]
fn synchronous_failed_session_removal_records_a_branch_deletion_failure() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir(tmp.path().join(".git")).unwrap();
    let mut runtime = open_fixture_runtime(
        tmp.path().to_path_buf(),
        &tmp.path().join("daemon"),
        DaemonGeneration::new(),
        ScriptedGit::new([
            ScriptedGitResult::Output {
                success: true,
                stdout: "",
                stderr: "",
            },
            ScriptedGitResult::Output {
                success: true,
                stdout: "",
                stderr: "",
            },
            ScriptedGitResult::Output {
                success: true,
                stdout: "",
                stderr: "",
            },
            ScriptedGitResult::Output {
                success: true,
                stdout: "",
                stderr: "",
            },
            ScriptedGitResult::Output {
                // The stable repository released the worktree registration.
                success: true,
                stdout: "",
                stderr: "",
            },
            ScriptedGitResult::Output {
                // The branch is merged into the workspace HEAD.
                success: true,
                stdout: "",
                stderr: "",
            },
            ScriptedGitResult::Output {
                success: false,
                stdout: "",
                stderr: "branch is locked",
            },
        ]),
        SystemSessionWorktreeIo::unreported(),
    )
    .unwrap();
    runtime
        .handle(SessionAction::Create, &operation(), &json!({"name":"one"}))
        .unwrap();
    let mut state = runtime.state().unwrap();
    let revision = state.state_revision;
    state.sessions[0].lifecycle = SessionLifecycle::Failed;
    state.sessions[0].failure = Some(Failure {
        stage: FailureStage::Create,
        summary: "create failed".into(),
    });
    runtime.store.replace_if_revision(revision, &state).unwrap();

    let error = runtime
        .handle(SessionAction::Remove, &operation(), &json!({"name":"one"}))
        .unwrap_err();

    assert!(
        matches!(&error, SessionRuntimeError::DurableFailure(summary) if summary.contains("git branch delete failed: branch is locked")),
        "{error:?}"
    );
    let failed = &runtime.state().unwrap().sessions[0];
    assert_eq!(failed.lifecycle, SessionLifecycle::Failed);
    assert_eq!(failed.failure.as_ref().unwrap().stage, FailureStage::Delete);
}

#[test]
fn adopts_a_non_worktree_stale_workspace_before_create_without_invoking_git() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir(tmp.path().join(".git")).unwrap();
    let stale = tmp.path().join(STATE_DIR).join(SESSIONS_DIR).join("test");
    std::fs::create_dir_all(&stale).unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let mut runtime = open_fixture_runtime(
        tmp.path().to_path_buf(),
        &tmp.path().join("daemon"),
        DaemonGeneration::new(),
        CountingGit {
            calls: Arc::clone(&calls),
        },
        SystemSessionWorktreeIo::unreported(),
    )
    .unwrap();

    let error = runtime
        .handle(SessionAction::Create, &operation(), &json!({"name":"test"}))
        .unwrap_err();

    assert!(matches!(
        error,
        SessionRuntimeError::OrphanRecoveryBlocked(ref summary)
            if summary.contains("not a registered Git worktree")
    ));
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    let lifecycle_state = runtime.state().unwrap();
    assert_eq!(lifecycle_state.sessions.len(), 1);
    assert_eq!(
        lifecycle_state.sessions[0].lifecycle,
        SessionLifecycle::Failed
    );
    assert_eq!(
        lifecycle_state.sessions[0].failure.as_ref().unwrap().stage,
        FailureStage::Integrity
    );
    assert_eq!(
        runtime.state().unwrap().operations,
        [] as [usagi_core::domain::session_lifecycle::OperationJournal; 0]
    );
}

#[test]
fn remove_forwards_force_to_the_worktree_removal() {
    let tmp = tempfile::tempdir().unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let mut runtime = open_fixture_runtime(
        tmp.path().to_path_buf(),
        &tmp.path().join("daemon"),
        DaemonGeneration::new(),
        RecordingGit {
            calls: Arc::clone(&calls),
        },
        SystemSessionWorktreeIo::unreported(),
    )
    .unwrap();
    runtime
        .handle(SessionAction::Create, &operation(), &json!({"name":"one"}))
        .unwrap();
    write_linked_worktree_marker(tmp.path(), &tmp.path().join(".usagi/sessions/one"));
    runtime
        .handle(
            SessionAction::Remove,
            &operation(),
            &json!({"name":"one", "force":true}),
        )
        .unwrap();

    assert_eq!(
        calls.lock().unwrap()[0].1[..3],
        ["worktree", "remove", "--force"]
    );
}

#[test]
fn remove_rejects_a_non_boolean_force_flag() {
    let (_tmp, mut runtime) = runtime(FakeSessionGit::ok());
    runtime
        .handle(SessionAction::Create, &operation(), &json!({"name":"one"}))
        .unwrap();

    assert_eq!(
        runtime
            .handle(
                SessionAction::Remove,
                &operation(),
                &json!({"name":"one", "force":"yes"}),
            )
            .unwrap_err(),
        SessionRuntimeError::InvalidRequest
    );
}

#[test]
fn existing_session_create_is_idempotent_for_the_same_legacy_role() {
    let (tmp, mut runtime) = runtime(FakeSessionGit::ok());
    runtime
        .handle(SessionAction::Create, &operation(), &json!({"name":"one"}))
        .unwrap();

    let reply = runtime
        .handle(SessionAction::Create, &operation(), &json!({"name":"one"}))
        .unwrap();

    assert_eq!(reply.body["sessions"].as_array().unwrap().len(), 1);
    std::fs::write(
        tmp.path().join(".usagi/roles.toml"),
        r#"version = 1
[roles.coder]
summary = "Implement"
scopes = ["session"]
instructions = "code"
"#,
    )
    .unwrap();
    assert!(matches!(
        runtime.handle(
            SessionAction::Create,
            &operation(),
            &json!({"name":"one", "role":"coder"}),
        ),
        Err(SessionRuntimeError::RoleConflict(None, Some(_)))
    ));
    assert!(matches!(
        runtime.session_role(SessionId::new()),
        Err(SessionRuntimeError::UnknownSession)
    ));
}

#[test]
fn existing_session_create_never_reparents_the_session() {
    let (_tmp, mut runtime) = runtime(FakeSessionGit::ok());
    let original_parent = SessionId::new();
    let different_parent = SessionId::new();
    let created = runtime
        .handle(
            SessionAction::Create,
            &operation(),
            &json!({"name":"one", "parent_session_id":original_parent}),
        )
        .unwrap();
    assert_eq!(
        created.body["sessions"][0]["parent_session_id"],
        json!(original_parent)
    );

    let existing = runtime
        .handle(
            SessionAction::Create,
            &operation(),
            &json!({"name":"one", "parent_session_id":different_parent}),
        )
        .unwrap();

    assert_eq!(existing.body["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(
        existing.body["sessions"][0]["parent_session_id"],
        json!(original_parent)
    );
}

#[test]
fn creator_conversation_survives_agent_reuse_restart_and_history_retention() {
    let (tmp, mut runtime) = runtime(FakeSessionGit::ok());
    let creator = AgentId::new();
    let first = AgentContinuationRef::new();
    let second = AgentContinuationRef::new();
    let mut expected = BTreeMap::new();
    for (name, continuation) in [("first", first), ("second", second)] {
        runtime
            .handle(
                SessionAction::Create,
                &operation(),
                &json!({
                    "name":name, "creator_agent_id":creator, "creator_continuation":continuation,
                }),
            )
            .unwrap();
        expected.insert(
            runtime.session_id(name).unwrap(),
            SessionConversations {
                creator: Some(continuation),
                director: Some(continuation),
            },
        );
    }
    // Reusing a session from a new conversation never rewrites its origin.
    runtime
        .handle(
            SessionAction::Create,
            &operation(),
            &json!({
                "name":"first", "creator_agent_id":creator, "creator_continuation":second,
            }),
        )
        .unwrap();
    assert_eq!(runtime.session_conversations().unwrap(), expected);
    drop(runtime);
    let restored = open_fixture_runtime(
        tmp.path().to_path_buf(),
        &tmp.path().join("daemon"),
        DaemonGeneration::new(),
        FakeSessionGit::ok(),
        SystemSessionWorktreeIo::unreported(),
    )
    .unwrap();
    assert_eq!(restored.session_conversations().unwrap(), expected);
    assert_eq!(
        restored
            .created_session_ids(&CallerRef {
                session_id: None,
                agent_id: creator
            })
            .unwrap(),
        expected.keys().copied().collect()
    );
}

#[test]
fn legacy_create_replay_accepts_newly_observed_creator_conversation_without_reassigning() {
    let (_tmp, mut runtime) = runtime(FakeSessionGit::ok());
    let creator = AgentId::new();
    let operation = operation();
    let mut payload = json!({"name":"legacy-owned", "creator_agent_id":creator});
    let original = runtime
        .handle(SessionAction::Create, &operation, &payload)
        .unwrap();
    // After an upgrade the authenticated boundary adds conversation metadata
    // even when the producer retries an operation admitted by the old daemon.
    payload["creator_continuation"] = json!(AgentContinuationRef::new());
    assert_eq!(
        runtime
            .handle(SessionAction::Create, &operation, &payload)
            .unwrap()
            .body,
        original.body
    );
    assert!(
        runtime.state().unwrap().sessions[0]
            .creator_continuation
            .is_none()
    );
    payload["name"] = json!("different-request");
    assert_eq!(
        runtime.handle(SessionAction::Create, &operation, &payload),
        Err(SessionRuntimeError::IdempotencyConflict)
    );
}

#[test]
fn creator_conversation_is_validated_and_part_of_create_replay_identity() {
    let (_tmp, mut runtime) = runtime(FakeSessionGit::ok());
    let creator = AgentId::new();
    let continuation = AgentContinuationRef::new();
    for payload in [
        json!({"name":"invalid", "creator_agent_id":creator, "creator_continuation":"invalid"}),
        json!({"name":"unowned", "creator_continuation":continuation}),
    ] {
        assert_eq!(
            runtime.handle(SessionAction::Create, &operation(), &payload),
            Err(SessionRuntimeError::InvalidRequest)
        );
    }
    let operation = operation();
    let mut payload =
        json!({"name":"owned", "creator_agent_id":creator, "creator_continuation":continuation});
    let first = runtime
        .handle(SessionAction::Create, &operation, &payload)
        .unwrap();
    assert_eq!(
        runtime
            .handle(SessionAction::Create, &operation, &payload)
            .unwrap()
            .body,
        first.body
    );
    payload["creator_continuation"] = json!(AgentContinuationRef::new());
    assert_eq!(
        runtime.handle(SessionAction::Create, &operation, &payload),
        Err(SessionRuntimeError::IdempotencyConflict)
    );
}

#[test]
fn legacy_conversation_stays_unknown_when_an_agent_starts_new_conversations() {
    let (tmp, mut runtime) = runtime(FakeSessionGit::ok());
    let creator = AgentId::new();
    runtime
        .handle(
            SessionAction::Create,
            &operation(),
            &json!({"name":"legacy", "creator_agent_id":creator}),
        )
        .unwrap();
    let legacy = runtime.session_id("legacy").unwrap();
    assert_eq!(
        runtime.session_conversations().unwrap()[&legacy],
        SessionConversations::default()
    );
    for name in ["new-a", "new-b"] {
        runtime.handle(SessionAction::Create, &operation(), &json!({
            "name":name, "creator_agent_id":creator, "creator_continuation":AgentContinuationRef::new()
        })).unwrap();
        assert_eq!(
            runtime.session_conversations().unwrap()[&legacy],
            SessionConversations::default()
        );
    }
    // There is deliberately no runtime-history input: collection cannot change membership.
    std::fs::write(tmp.path().join("daemon/sessions.json"), "not json").unwrap();

    assert_eq!(runtime.revision(), Err(SessionRuntimeError::Storage));
    assert_eq!(
        runtime.session_lifecycles(),
        Err(SessionRuntimeError::Storage)
    );
    assert_eq!(
        runtime.session_conversations(),
        Err(SessionRuntimeError::Storage)
    );
}

#[test]
fn authenticated_creator_exclusively_owns_the_session_name_and_identity() {
    let (_tmp, mut runtime) = runtime(FakeSessionGit::ok());
    let parent = SessionId::new();
    let creator = AgentId::new();
    let caller = CallerRef {
        session_id: Some(parent),
        agent_id: creator,
    };
    runtime
        .handle(
            SessionAction::Create,
            &operation(),
            &json!({
                "name": "owned",
                "parent_session_id": parent,
                "creator_agent_id": creator,
            }),
        )
        .unwrap();

    let durable = runtime.state().unwrap();
    let session = &durable.sessions[0];
    assert_eq!(session.parent_session_id, Some(parent));
    assert_eq!(session.creator_agent_id, Some(creator));
    assert_eq!(
        runtime.created_session_ids(&caller).unwrap(),
        BTreeSet::from([session.session_id])
    );
    assert_eq!(
        runtime.created_session_id("owned", &caller).unwrap(),
        session.session_id
    );
    assert_eq!(
        runtime.created_session_record_id("owned", &caller).unwrap(),
        session.session_id
    );
    runtime.authorize_create_or_reuse("owned", &caller).unwrap();
    runtime
        .authorize_create_or_reuse("new-name", &caller)
        .unwrap();

    for unrelated in [
        CallerRef {
            session_id: Some(parent),
            agent_id: AgentId::new(),
        },
        CallerRef {
            session_id: Some(SessionId::new()),
            agent_id: creator,
        },
    ] {
        assert!(runtime.created_session_ids(&unrelated).unwrap().is_empty());
        assert_eq!(
            runtime.created_session_id("owned", &unrelated),
            Err(SessionRuntimeError::PermissionDenied)
        );
        assert_eq!(
            runtime.created_session_record_id("owned", &unrelated),
            Err(SessionRuntimeError::PermissionDenied)
        );
        assert_eq!(
            runtime.authorize_create_or_reuse("owned", &unrelated),
            Err(SessionRuntimeError::PermissionDenied)
        );
        assert_eq!(
            runtime.handle(
                SessionAction::Create,
                &operation(),
                &json!({
                    "name": "owned",
                    "parent_session_id": unrelated.session_id,
                    "creator_agent_id": unrelated.agent_id,
                }),
            ),
            Err(SessionRuntimeError::PermissionDenied)
        );
        assert_eq!(
            runtime.handle(
                SessionAction::Remove,
                &operation(),
                &json!({
                    "name": "owned",
                    "parent_session_id": unrelated.session_id,
                    "creator_agent_id": unrelated.agent_id,
                }),
            ),
            Err(SessionRuntimeError::PermissionDenied)
        );
    }
}

#[test]
fn creator_metadata_is_validated_and_failed_records_are_removal_only() {
    let (_failed_tmp, mut failed_runtime) = runtime(FakeSessionGit::fail());
    let (_tmp, mut runtime) = runtime(FakeSessionGit::ok());
    let parent = SessionId::new();
    let creator = AgentId::new();
    let caller = CallerRef {
        session_id: Some(parent),
        agent_id: creator,
    };
    runtime
        .handle(
            SessionAction::Create,
            &operation(),
            &json!({
                "name": "owned",
                "parent_session_id": parent,
                "creator_agent_id": creator,
            }),
        )
        .unwrap();
    assert_eq!(
        runtime.created_session_id("missing", &caller),
        Err(SessionRuntimeError::UnknownSession)
    );
    assert_eq!(
        runtime.created_session_record_id("missing", &caller),
        Err(SessionRuntimeError::UnknownSession)
    );
    assert_eq!(
        runtime.handle(
            SessionAction::Remove,
            &operation(),
            &json!({
                "name": "missing",
                "parent_session_id": parent,
                "creator_agent_id": creator,
            }),
        ),
        Err(SessionRuntimeError::UnknownSession)
    );
    assert!(
        runtime.snapshot().unwrap()["sessions"][0]
            .get("creator_agent_id")
            .is_none()
    );
    assert!(matches!(
        failed_runtime.handle(
            SessionAction::Create,
            &operation(),
            &json!({
                "name": "failed-owned",
                "parent_session_id": parent,
                "creator_agent_id": creator,
            }),
        ),
        Err(SessionRuntimeError::SessionWorkspaceCreationFailed { .. })
    ));
    assert_eq!(
        failed_runtime.created_session_id("failed-owned", &caller),
        Err(SessionRuntimeError::UnknownSession)
    );
    assert!(
        failed_runtime
            .created_session_record_id("failed-owned", &caller)
            .is_ok()
    );
    runtime
        .handle(
            SessionAction::Remove,
            &operation(),
            &json!({
                "name": "owned",
                "parent_session_id": parent,
                "creator_agent_id": creator,
            }),
        )
        .unwrap();
    assert!(runtime.created_session_ids(&caller).unwrap().is_empty());
}

#[test]
fn creator_metadata_and_base_ref_validation_fail_before_effect() {
    let (_tmp, mut runtime) = runtime(FakeSessionGit::ok());
    let parent = SessionId::new();
    let creator = AgentId::new();
    for payload in [
        json!({"name":"invalid-creator", "creator_agent_id":"not-a-resource-id"}),
        json!({
            "name": "invalid-base-ref",
            "base_ref": "main",
            "parent_session_id": parent,
            "creator_agent_id": creator,
        }),
    ] {
        assert_eq!(
            runtime.handle(SessionAction::Create, &operation(), &payload),
            Err(SessionRuntimeError::InvalidRequest)
        );
    }
    assert_eq!(
        runtime.handle(
            SessionAction::Remove,
            &operation(),
            &json!({"name":"missing", "creator_agent_id":"not-a-resource-id"}),
        ),
        Err(SessionRuntimeError::InvalidRequest)
    );
}

#[test]
fn creator_authorization_reports_unreadable_state() {
    let (tmp, runtime) = runtime(FakeSessionGit::ok());
    let caller = CallerRef {
        session_id: Some(SessionId::new()),
        agent_id: AgentId::new(),
    };
    std::fs::write(tmp.path().join("daemon/sessions.json"), "not json").unwrap();

    assert_eq!(
        runtime.created_session_ids(&caller),
        Err(SessionRuntimeError::Storage)
    );
    assert_eq!(
        runtime.created_session_id("owned", &caller),
        Err(SessionRuntimeError::Storage)
    );
    assert_eq!(
        runtime.created_session_record_id("owned", &caller),
        Err(SessionRuntimeError::Storage)
    );
    assert_eq!(
        runtime.authorize_create_or_reuse("owned", &caller),
        Err(SessionRuntimeError::Storage)
    );
}

#[test]
fn delegated_role_defaults_apply_only_to_new_sessions_and_respect_user_policy() {
    let (tmp, mut runtime) = runtime(FakeSessionGit::ok());
    let caller = AgentId::new();
    let manual = json!({"name":"manual"});
    let delegated = json!({"name":"leaf", "creator_agent_id":caller});
    let mut create = |payload: &Value| {
        runtime
            .handle(SessionAction::Create, &operation(), payload)
            .unwrap();
        let id = runtime
            .session_id(payload["name"].as_str().unwrap())
            .unwrap();
        runtime.session_role(id).unwrap()
    };
    assert_eq!(create(&manual), None);
    assert_eq!(create(&delegated).unwrap().as_str(), "worker");
    std::fs::write(
        tmp.path().join(".usagi/roles.toml"),
        "version = 1\n[defaults]\nsession = \"reviewer\"\n",
    )
    .unwrap();
    assert_eq!(create(&manual), None);
    assert_eq!(create(&delegated).unwrap().as_str(), "worker");
    assert_eq!(
        create(&json!({"name":"check","creator_agent_id":caller}))
            .unwrap()
            .as_str(),
        "reviewer"
    );
    assert_eq!(
        create(&json!({"name":"team","creator_agent_id":caller,"role":"manager"}))
            .unwrap()
            .as_str(),
        "manager"
    );
}

#[test]
fn catalog_default_assignment_is_stable_and_conflicting_role_is_rejected() {
    let (tmp, mut runtime) = runtime(FakeSessionGit::ok());
    std::fs::write(
        tmp.path().join(".usagi/roles.toml"),
        r#"version = 1
[defaults]
session = "coder"
[roles.coder]
summary = "Implement"
scopes = ["session"]
instructions = "code"
[roles.reviewer]
summary = "Review"
scopes = ["session"]
instructions = "review"
"#,
    )
    .unwrap();

    let created = runtime
        .handle(SessionAction::Create, &operation(), &json!({"name":"one"}))
        .unwrap();
    assert_eq!(created.body["sessions"][0]["role_id"], "coder");
    let replay = runtime
        .handle(SessionAction::Create, &operation(), &json!({"name":"one"}))
        .unwrap();
    assert_eq!(replay.body["sessions"].as_array().unwrap().len(), 1);
    assert!(matches!(
        runtime.handle(
            SessionAction::Create,
            &operation(),
            &json!({"name":"one", "role":"reviewer"}),
        ),
        Err(SessionRuntimeError::RoleConflict(..))
    ));
    assert!(matches!(
        runtime.handle(
            SessionAction::Create,
            &operation(),
            &json!({"name":"one", "role":"missing"}),
        ),
        Err(SessionRuntimeError::InvalidRole(_))
    ));
    let id = runtime.session_id("one").unwrap();
    assert_eq!(runtime.session_role(id).unwrap().unwrap().as_str(), "coder");

    std::fs::write(
        tmp.path().join(".usagi/roles.toml"),
        r#"version = 1
[defaults]
session = "coder"
[roles.coder]
summary = "Changed summary"
scopes = ["session"]
instructions = "changed"
"#,
    )
    .unwrap();
    let snapshot = runtime.snapshot().unwrap();
    assert_eq!(snapshot["sessions"][0]["role_id"], "coder");
    assert_eq!(snapshot["sessions"][0]["role_summary"], "Changed summary");
    let status = runtime
        .handle(SessionAction::Status, &operation(), &json!({}))
        .unwrap();
    assert_eq!(status.body["sessions"][0]["role_id"], "coder");
    assert_eq!(
        status.body["sessions"][0]["role_summary"],
        "Changed summary"
    );

    assert_eq!(
        runtime
            .handle(
                SessionAction::Create,
                &operation(),
                &json!({"name":"invalid", "role":"Bad"}),
            )
            .unwrap_err(),
        SessionRuntimeError::InvalidRequest
    );

    std::fs::write(
        tmp.path().join(".usagi/roles.toml"),
        r#"version = 1
[roles.reviewer]
summary = "Review"
scopes = ["session"]
instructions = "review"
"#,
    )
    .unwrap();
    assert!(matches!(
        runtime.handle(SessionAction::Create, &operation(), &json!({"name":"one"})),
        Err(SessionRuntimeError::InvalidRole(_))
    ));
}

#[test]
fn malformed_catalog_fails_create_before_git_effect() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(tmp.path().join(".usagi")).unwrap();
    std::fs::write(tmp.path().join(".usagi/roles.toml"), "version = 99\n").unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    let mut runtime = open_fixture_runtime(
        tmp.path().to_path_buf(),
        &tmp.path().join("daemon"),
        DaemonGeneration::new(),
        FakeSessionGit::ok(),
        FakeSessionWorktreeIo {
            occupied: false,
            build_calls: Arc::clone(&calls),
        },
    )
    .unwrap();
    assert!(matches!(
        runtime.handle(SessionAction::Create, &operation(), &json!({"name":"one"})),
        Err(SessionRuntimeError::InvalidRole(_))
    ));
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    std::fs::write(
        tmp.path().join(".usagi/roles.toml"),
        r#"version = 1
[roles.director]
summary = "Direct"
scopes = ["root"]
instructions = "direct"
"#,
    )
    .unwrap();
    assert!(matches!(
        runtime.handle(
            SessionAction::Create,
            &operation(),
            &json!({"name":"one", "role":"director"}),
        ),
        Err(SessionRuntimeError::InvalidRole(_))
    ));
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[test]
fn effective_role_catalog_rejects_a_malformed_catalog() {
    let (tmp, runtime) = runtime(FakeSessionGit::ok());
    std::fs::write(tmp.path().join(".usagi/roles.toml"), "version = 99\n").unwrap();

    assert!(matches!(
        runtime.effective_role_catalog(),
        Err(SessionRuntimeError::InvalidRole(message))
            if message == "effective role catalog is invalid"
    ));
}

#[test]
fn worktree_failure_detail_is_single_line_bounded_and_nonempty() {
    assert_eq!(
        worktree_failure_detail("git worktree add failed: fatal: first\nsecond"),
        "fatal: first"
    );
    assert_eq!(
        worktree_failure_detail("\n\t"),
        "Git rejected workspace creation"
    );
    assert_eq!(
        worktree_failure_detail(&"x".repeat(200)).chars().count(),
        160
    );
}
#[test]
fn operation_id_is_idempotent_only_for_the_same_semantic_request() {
    let (_tmp, mut runtime) = runtime(FakeSessionGit::ok());
    let operation = operation();
    runtime
        .handle(SessionAction::Create, &operation, &json!({"name":"one"}))
        .unwrap();
    assert!(
        runtime
            .handle(SessionAction::Create, &operation, &json!({"name":"one"}))
            .is_ok()
    );
    assert_eq!(
        runtime
            .handle(SessionAction::Create, &operation, &json!({"name":"two"}))
            .unwrap_err(),
        SessionRuntimeError::IdempotencyConflict
    );
}

#[test]
fn replaying_a_successful_create_after_daemon_restart_does_not_create_twice() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir(tmp.path().join(".git")).unwrap();
    let operation = operation();
    let first_calls = Arc::new(AtomicUsize::new(0));
    let mut first = open_fixture_runtime(
        tmp.path().to_path_buf(),
        &tmp.path().join("daemon"),
        DaemonGeneration::new(),
        CountingGit {
            calls: Arc::clone(&first_calls),
        },
        SystemSessionWorktreeIo::unreported(),
    )
    .unwrap();

    let created = first
        .handle(SessionAction::Create, &operation, &json!({"name":"one"}))
        .unwrap();
    // Resolve + attribute scan + branch + metadata + config + checkout. The
    // replay below performs none of them.
    assert_eq!(first_calls.load(Ordering::SeqCst), 6);
    drop(first);

    let replay_calls = Arc::new(AtomicUsize::new(0));
    let mut restarted = open_fixture_runtime(
        tmp.path().to_path_buf(),
        &tmp.path().join("daemon"),
        DaemonGeneration::new(),
        CountingGit {
            calls: Arc::clone(&replay_calls),
        },
        SystemSessionWorktreeIo::unreported(),
    )
    .unwrap();
    let replayed = restarted
        .handle(SessionAction::Create, &operation, &json!({"name":"one"}))
        .unwrap();

    assert_eq!(replayed.body, created.body);
    assert_eq!(replay_calls.load(Ordering::SeqCst), 0);
    assert_eq!(replayed.body["sessions"].as_array().unwrap().len(), 1);
}

#[test]
fn failed_create_replays_the_same_failure_without_repeating_the_effect() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir(tmp.path().join(".git")).unwrap();
    let state_dir = tmp.path().join("daemon");
    let operation = operation();
    let first_calls = Arc::new(AtomicUsize::new(0));
    let mut first = open_fixture_runtime(
        tmp.path().to_path_buf(),
        &state_dir,
        DaemonGeneration::new(),
        OutcomeGit {
            succeeds: false,
            calls: Arc::clone(&first_calls),
        },
        SystemSessionWorktreeIo::unreported(),
    )
    .unwrap();

    let failed = first
        .handle(SessionAction::Create, &operation, &json!({"name":"one"}))
        .unwrap_err();
    let replayed = first
        .handle(SessionAction::Create, &operation, &json!({"name":"one"}))
        .unwrap_err();
    assert_eq!(replayed.safe_message(), failed.safe_message());
    assert_eq!(
        first
            .handle(SessionAction::Create, &operation, &json!({"name":"two"}))
            .unwrap_err(),
        SessionRuntimeError::IdempotencyConflict
    );
    // Resolve + attribute scan + failed branch creation. The replay above
    // performs none of them.
    assert_eq!(first_calls.load(Ordering::SeqCst), 3);
    assert_eq!(
        first.state().unwrap().operations[0].status,
        OperationStatus::Failed
    );
    drop(first);

    let restart_calls = Arc::new(AtomicUsize::new(0));
    let mut restarted = open_fixture_runtime(
        tmp.path().to_path_buf(),
        &state_dir,
        DaemonGeneration::new(),
        OutcomeGit {
            succeeds: true,
            calls: Arc::clone(&restart_calls),
        },
        SystemSessionWorktreeIo::unreported(),
    )
    .unwrap();
    let reopened = restarted
        .handle(SessionAction::Create, &operation, &json!({"name":"one"}))
        .unwrap_err();
    assert_eq!(reopened.safe_message(), failed.safe_message());
    assert_eq!(restart_calls.load(Ordering::SeqCst), 0);
}

/// The real filesystem boundary with a reporter the test can read, so a forced
/// removal is asserted on rather than appended to anybody's error log.
fn recording_worktree_io() -> (SystemSessionWorktreeIo, Arc<Mutex<Vec<String>>>) {
    let reports = Arc::new(Mutex::new(Vec::new()));
    let io = SystemSessionWorktreeIo::new(Arc::new({
        let reports = Arc::clone(&reports);
        move |message: &str| reports.lock().unwrap().push(message.to_owned())
    }));
    (io, reports)
}

/// One report for the worktree deleted inside the tree without Git, then one
/// for the registration the owning repository refused to release.
fn assert_tree_then_registration_override_reported(reports: &[String]) {
    assert_eq!(reports.len(), 2, "{reports:?}");
    assert!(reports[0].starts_with("forced session removal deletes "));
    assert!(reports[0].contains(" without git: "));
    assert!(reports[1].starts_with("forced session removal overrides git for "));
}

#[test]
fn failed_remove_replays_the_same_failure_without_repeating_the_effect() {
    let tmp = tempfile::tempdir().unwrap();
    let state_dir = tmp.path().join("daemon");
    let create_calls = Arc::new(AtomicUsize::new(0));
    let mut creator = open_fixture_runtime(
        tmp.path().to_path_buf(),
        &state_dir,
        DaemonGeneration::new(),
        OutcomeGit {
            succeeds: true,
            calls: Arc::clone(&create_calls),
        },
        SystemSessionWorktreeIo::unreported(),
    )
    .unwrap();
    creator
        .handle(SessionAction::Create, &operation(), &json!({"name":"one"}))
        .unwrap();
    let session_root = tmp.path().join(STATE_DIR).join(SESSIONS_DIR).join("one");
    std::fs::create_dir_all(&session_root).unwrap();
    write_linked_worktree_marker(tmp.path(), &session_root);
    drop(creator);

    let operation = operation();
    let first_calls = Arc::new(AtomicUsize::new(0));
    let (io, reports) = recording_worktree_io();
    let mut first = open_fixture_runtime(
        tmp.path().to_path_buf(),
        &state_dir,
        DaemonGeneration::new(),
        OutcomeGit {
            succeeds: false,
            calls: Arc::clone(&first_calls),
        },
        io,
    )
    .unwrap();
    let failed = first
        .handle(
            SessionAction::Remove,
            &operation,
            &json!({"name":"one", "force":true}),
        )
        .unwrap_err();
    let replayed = first
        .handle(
            SessionAction::Remove,
            &operation,
            &json!({"name":"one", "force":true}),
        )
        .unwrap_err();
    assert_eq!(replayed.safe_message(), failed.safe_message());
    assert_eq!(
        first
            .handle(
                SessionAction::Remove,
                &operation,
                &json!({"name":"one", "force":false}),
            )
            .unwrap_err(),
        SessionRuntimeError::IdempotencyConflict
    );
    // One effect, three Git calls: the forced removal goes past the refusal
    // inside the tree and deletes it, the owning repository then refuses to
    // release the registration, and it refuses the override of that refusal
    // too, which is what fails the teardown. Neither replay runs Git again.
    assert_eq!(first_calls.load(Ordering::SeqCst), 3);
    assert!(!session_root.exists());
    // Both overrides reach the injected reporter, and only once each: the
    // replays report nothing more.
    assert_tree_then_registration_override_reported(&reports.lock().unwrap());
    assert_eq!(
        first.state().unwrap().operations[1].status,
        OperationStatus::Failed
    );
    drop(first);

    let restart_calls = Arc::new(AtomicUsize::new(0));
    let mut restarted = open_fixture_runtime(
        tmp.path().to_path_buf(),
        &state_dir,
        DaemonGeneration::new(),
        OutcomeGit {
            succeeds: true,
            calls: Arc::clone(&restart_calls),
        },
        SystemSessionWorktreeIo::unreported(),
    )
    .unwrap();
    let reopened = restarted
        .handle(
            SessionAction::Remove,
            &operation,
            &json!({"name":"one", "force":true}),
        )
        .unwrap_err();
    assert_eq!(reopened.safe_message(), failed.safe_message());
    assert_eq!(
        restarted
            .handle(
                SessionAction::Remove,
                &operation,
                &json!({"name":"one", "force":false}),
            )
            .unwrap_err(),
        SessionRuntimeError::IdempotencyConflict
    );
    assert_eq!(restart_calls.load(Ordering::SeqCst), 0);
}

#[test]
fn resolver_requires_complete_available_scope_and_restart_reconciles_interrupted_work() {
    let (tmp, mut runtime) = runtime(FakeSessionGit::ok());
    let created = runtime
        .handle(SessionAction::Create, &operation(), &json!({"name":"one"}))
        .unwrap();
    let session = created.body["sessions"][0].clone();
    let workspace = serde_json::from_value(created.body["workspace_id"].clone()).unwrap();
    let session_id = serde_json::from_value(session["session_id"].clone()).unwrap();
    let worktree_id = serde_json::from_value(session["worktree_id"].clone()).unwrap();
    assert!(
        runtime
            .resolve_scope(workspace, session_id, worktree_id)
            .is_ok()
    );
    assert_eq!(
        runtime
            .resolve_scope(WorkspaceId::new(), session_id, worktree_id)
            .unwrap_err(),
        SessionRuntimeError::ScopeUnavailable
    );

    let operation = OperationId::new();
    runtime
        .store
        .apply(
            runtime.generation,
            LifecycleEvent::ReserveCreate {
                name: "interrupted".into(),
                role_id: None,
                parent_session_id: None,
                creator_agent_id: None,
                creator_continuation: None,
                operation: journal(
                    operation,
                    runtime.generation,
                    semantic_key(SessionAction::Create, "interrupted"),
                ),
            },
            Utc::now(),
        )
        .unwrap();
    let mut restarted = open_fixture_runtime(
        tmp.path().to_path_buf(),
        &tmp.path().join("daemon"),
        DaemonGeneration::new(),
        FakeSessionGit::ok(),
        SystemSessionWorktreeIo::unreported(),
    )
    .unwrap();
    // Both the completed `Available` session and the interrupted work,
    // reconciled to `Failed` on restart, are projected to the client.
    let snapshot = restarted.snapshot().unwrap();
    let listed = snapshot["sessions"].as_array().unwrap();
    assert_eq!(listed.len(), 2);
    let interrupted = listed
        .iter()
        .find(|session| session["name"] == "interrupted")
        .unwrap();
    assert_eq!(interrupted["lifecycle"], "failed");
    assert_eq!(
        interrupted["failure"]["summary"],
        "interrupted; explicit recovery required"
    );
    assert_eq!(
        restarted.state().unwrap().sessions[1]
            .failure
            .as_ref()
            .unwrap()
            .summary,
        "interrupted; explicit recovery required"
    );
    assert_eq!(
        restarted.state().unwrap().operations[1].status,
        OperationStatus::Failed
    );
    assert_eq!(
        restarted
            .handle(
                SessionAction::Create,
                &operation.to_string(),
                &json!({"name":"interrupted"})
            )
            .unwrap_err()
            .safe_message(),
        "interrupted; explicit recovery required"
    );
}

#[test]
fn open_repairs_a_legacy_failed_session_and_replays_failure() {
    let (tmp, mut runtime) = runtime(FakeSessionGit::ok());
    let operation = operation();
    runtime
        .handle(SessionAction::Create, &operation, &json!({"name":"legacy"}))
        .unwrap();
    let mut legacy = runtime.state().unwrap();
    let revision = legacy.state_revision;
    legacy.sessions[0].lifecycle = SessionLifecycle::Failed;
    legacy.sessions[0].failure = Some(Failure {
        stage: FailureStage::Create,
        summary: "legacy create failed".into(),
    });
    legacy.sessions[0].operation_id = None;
    legacy.operations[0].status = OperationStatus::Succeeded;
    runtime
        .store
        .replace_if_revision(revision, &legacy)
        .unwrap();
    let error = with_lifecycle_writes_blocked(&mut runtime, |_| {
        open_fixture_runtime(
            tmp.path().to_path_buf(),
            &tmp.path().join("daemon"),
            DaemonGeneration::new(),
            FakeSessionGit::ok(),
            SystemSessionWorktreeIo::unreported(),
        )
        .err()
        .expect("legacy repair must persist before startup succeeds")
    });
    assert_eq!(error, SessionRuntimeError::Storage);
    drop(runtime);

    let mut reopened = open_fixture_runtime(
        tmp.path().to_path_buf(),
        &tmp.path().join("daemon"),
        DaemonGeneration::new(),
        FakeSessionGit::ok(),
        SystemSessionWorktreeIo::unreported(),
    )
    .unwrap();
    let repaired = reopened.state().unwrap();
    assert_eq!(repaired.operations[0].status, OperationStatus::Failed);
    assert_eq!(
        repaired.sessions[0].operation_id,
        Some(repaired.operations[0].operation_id)
    );
    assert_eq!(
        reopened
            .handle(SessionAction::Create, &operation, &json!({"name":"legacy"}))
            .unwrap_err()
            .safe_message(),
        "legacy create failed"
    );
}

#[test]
fn restart_from_another_directory_uses_the_shared_session_state_and_root() {
    let tmp = tempfile::tempdir().unwrap();
    let original_root = tmp.path().join("original");
    let another_directory = tmp.path().join("another");
    let state_dir = tmp.path().join("shared-daemon");
    std::fs::create_dir_all(&original_root).unwrap();
    std::fs::create_dir_all(&another_directory).unwrap();

    let mut first = open_fixture_runtime(
        original_root.clone(),
        &state_dir,
        DaemonGeneration::new(),
        FakeSessionGit::ok(),
        SystemSessionWorktreeIo::unreported(),
    )
    .unwrap();
    first
        .handle(SessionAction::Create, &operation(), &json!({"name":"one"}))
        .unwrap();
    drop(first);

    let restarted = open_fixture_runtime(
        another_directory,
        &state_dir,
        DaemonGeneration::new(),
        FakeSessionGit::ok(),
        SystemSessionWorktreeIo::unreported(),
    )
    .unwrap();

    assert_eq!(restarted.repository_root(), original_root);
    assert_eq!(
        restarted.snapshot().unwrap()["sessions"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn first_shared_start_migrates_legacy_repository_session_state() {
    let tmp = tempfile::tempdir().unwrap();
    let repository = tmp.path().join("repository");
    let legacy_dir = project_data_dir(&repository);
    let state_dir = tmp.path().join("shared-daemon");
    let mut legacy = WorkspaceLifecycleState::new(WorkspaceId::new(), Utc::now());
    legacy.sessions.push(ManagedSession::new_creating(
        "legacy".into(),
        OperationId::new(),
        Utc::now(),
    ));
    let original = legacy_dir.join("lifecycle-state.json");
    json_file::write_atomic(&legacy_dir, &original, &legacy).unwrap();
    let bytes = std::fs::read(&original).unwrap();
    let store = FileSessionLifecycle::new(&state_dir);
    assert_eq!(
        SessionRuntime::bound_workspace_root(&store, repository.clone()).unwrap(),
        repository
    );
    assert!(
        !state_dir.exists(),
        "the pre-fence lookup must stay read-only"
    );

    // A failed first commit must leave the legacy snapshot available for retry.
    let blocked = state_dir.join(".lock");
    std::fs::create_dir_all(&blocked).unwrap();
    assert!(store.initialize(&repository, Utc::now()).is_err());
    assert_eq!(std::fs::read(&original).unwrap(), bytes);
    assert!(!state_dir.join("sessions.json").exists());
    std::fs::remove_dir(blocked).unwrap();

    let migrated = SessionRuntime::open_at(
        repository.clone(),
        store,
        tmp.path(),
        DaemonGeneration::new(),
        FakeSessionGit::ok(),
        SystemSessionWorktreeIo::unreported(),
    )
    .unwrap();

    assert_eq!(migrated.repo_root, repository);
    assert_eq!(migrated.state().unwrap().sessions[0].name, "legacy");
    // The interrupted `Creating` reservation is reconciled to `Failed` on
    // open and then projected, so the migrated name is visible and removable.
    let listed = migrated.snapshot().unwrap();
    let sessions = listed["sessions"].as_array().unwrap();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0]["name"], "legacy");
    assert_eq!(sessions[0]["lifecycle"], "failed");
    assert!(state_dir.join("sessions.json").is_file());
    assert!(!original.exists());

    // Stale legacy data after a failed cleanup cannot replace the new binding.
    let root_id = migrated.root_worktree_id;
    let state = migrated.state().unwrap();
    drop(migrated);
    std::fs::write(&original, "stale").unwrap();
    let reopened = open_fixture_runtime(
        repository,
        &state_dir,
        DaemonGeneration::new(),
        FakeSessionGit::ok(),
        SystemSessionWorktreeIo::unreported(),
    )
    .unwrap();
    assert_eq!(reopened.root_worktree_id, root_id);
    assert_eq!(reopened.state().unwrap(), state);
    assert_eq!(std::fs::read(&original).unwrap(), b"stale");
}

#[test]
fn create_recursively_mirrors_plain_entries_and_adds_a_worktree_per_nested_repository() {
    let tmp = tempfile::tempdir().unwrap();
    let workspace = tmp.path().join("workspace");
    let destination = workspace.join(".usagi/sessions/feature");
    let nested_repo = workspace.join("services/api");
    std::fs::create_dir_all(nested_repo.join(".git")).unwrap();
    std::fs::create_dir_all(workspace.join("docs")).unwrap();
    std::fs::write(workspace.join("README.md"), "read me").unwrap();
    std::fs::write(workspace.join("docs/guide.md"), "guide").unwrap();

    let git = RecordingGit::new();
    SystemSessionWorktreeIo::unreported()
        .build_session_tree(
            &git,
            &workspace,
            &destination,
            "usagi/feature",
            Some("refs/remotes/origin/main"),
        )
        .unwrap();

    assert_eq!(
        std::fs::read_to_string(destination.join("README.md")).unwrap(),
        "read me"
    );
    assert_eq!(
        std::fs::read_to_string(destination.join("docs/guide.md")).unwrap(),
        "guide"
    );
    let calls = git.calls.lock().unwrap();
    assert_eq!(calls.len(), 6);
    assert_eq!(
        calls.first().map(|(_, args)| args.as_slice()),
        Some(
            [
                "rev-parse".into(),
                "--verify".into(),
                "--end-of-options".into(),
                "refs/remotes/origin/main^{commit}".into(),
            ]
            .as_slice()
        )
    );
    assert_eq!(
        calls.get(3),
        Some(&(
            nested_repo,
            vec![
                "worktree".into(),
                "add".into(),
                "--no-checkout".into(),
                "--".into(),
                destination
                    .join("services/api")
                    .to_string_lossy()
                    .into_owned(),
                "usagi/feature".into(),
            ],
        ))
    );
}

#[test]
fn opening_a_repository_migrates_v1_usagi_ignore_rules() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir(tmp.path().join(".git")).unwrap();
    std::fs::write(
        tmp.path().join(".gitignore"),
        "target\n.usagi/*\n!.usagi/issues/\n.usagi/issues/index.json\n",
    )
    .unwrap();

    let _runtime = open_fixture_runtime(
        tmp.path().to_path_buf(),
        &tmp.path().join("daemon"),
        DaemonGeneration::new(),
        FakeSessionGit::ok(),
        SystemSessionWorktreeIo::unreported(),
    )
    .unwrap();

    assert_eq!(
        std::fs::read_to_string(tmp.path().join(".usagi/.gitignore")).unwrap(),
        usagi_core::infrastructure::gitignore::USAGI_GITIGNORE
    );
    assert_eq!(
        std::fs::read_to_string(tmp.path().join(".gitignore")).unwrap(),
        "target\n"
    );
}

#[test]
fn bound_workspace_root_predicts_the_root_open_binds() {
    let tmp = tempfile::tempdir().unwrap();
    let data_home = tmp.path().join("data");
    let state_dir = data_home.join("daemon/w/tenant");
    let first = tmp.path().join("first");
    let second = tmp.path().join("second");
    std::fs::create_dir_all(&first).unwrap();
    std::fs::create_dir_all(&second).unwrap();

    // A fresh workspace binds the predicted candidate. Its shared data home
    // sits above the workspace subtrees.
    assert_eq!(
        SessionRuntime::bound_workspace_root(&FileSessionLifecycle::new(&state_dir), first.clone())
            .unwrap(),
        first
    );
    let runtime = SessionRuntime::open_at(
        first.clone(),
        FileSessionLifecycle::new(&state_dir),
        &data_home,
        DaemonGeneration::new(),
        FakeSessionGit::ok(),
        SystemSessionWorktreeIo::unreported(),
    )
    .unwrap();
    assert_eq!(runtime.repository_root(), first);
    assert_eq!(runtime.data_home, data_home);
    drop(runtime);

    // Durable state: the stored root wins over a different candidate for the
    // prediction and for `open_at` alike, so the fence cannot key a workspace
    // the runtime will not own.
    assert_eq!(
        SessionRuntime::bound_workspace_root(
            &FileSessionLifecycle::new(&state_dir),
            second.clone()
        )
        .unwrap(),
        first
    );
    let reopened = SessionRuntime::open_at(
        second,
        FileSessionLifecycle::new(&state_dir),
        &data_home,
        DaemonGeneration::new(),
        FakeSessionGit::ok(),
        SystemSessionWorktreeIo::unreported(),
    )
    .unwrap();
    assert_eq!(reopened.repository_root(), first);
    assert_eq!(reopened.data_home, data_home);
}

#[test]
fn bound_workspace_root_reports_unreadable_state() {
    let tmp = tempfile::tempdir().unwrap();
    let state_dir = tmp.path().join("daemon");
    std::fs::create_dir_all(&state_dir).unwrap();
    std::fs::write(state_dir.join("sessions.json"), "not json").unwrap();
    assert_eq!(
        SessionRuntime::bound_workspace_root(
            &FileSessionLifecycle::new(&state_dir),
            tmp.path().to_path_buf()
        ),
        Err(SessionRuntimeError::Storage)
    );
}

#[test]
fn session_id_reports_unreadable_state() {
    let (tmp, mut runtime) = runtime(FakeSessionGit::ok());
    runtime
        .handle(SessionAction::Create, &operation(), &json!({"name": "one"}))
        .unwrap();
    let session_id = runtime.session_id("one").unwrap();
    assert!(runtime.session_scope_by_id(session_id).is_ok());
    assert_eq!(
        runtime.session_id("missing"),
        Err(SessionRuntimeError::UnknownSession)
    );
    std::fs::write(tmp.path().join("daemon/sessions.json"), "not json").unwrap();

    assert_eq!(runtime.session_id("one"), Err(SessionRuntimeError::Storage));
}

#[test]
fn pending_teardowns_skip_incomplete_delete_records() {
    let (_tmp, runtime) = runtime(FakeSessionGit::ok());
    let mut missing_plan =
        ManagedSession::new_creating("missing-plan".into(), OperationId::new(), Utc::now());
    missing_plan.lifecycle = SessionLifecycle::Deleting;
    let mut missing_operation =
        ManagedSession::new_creating("missing-operation".into(), OperationId::new(), Utc::now());
    missing_operation.lifecycle = SessionLifecycle::Deleting;
    missing_operation.delete_plan = Some(DeletePlan {
        target_kind: SessionRemovalTarget::Managed,
        targets: vec!["missing-operation".into()],
        force: false,
        delete_branch: false,
        branch_scope: SessionBranchScope::SessionOnly,
        branch_name: None,
        force_delete_branch: false,
        merged_head_oid: None,
    });
    missing_operation.operation_id = None;

    let mut state = runtime.state().unwrap();
    let revision = state.state_revision;
    state.state_revision += 1;
    state.sessions = vec![missing_plan, missing_operation];
    runtime.store.replace_if_revision(revision, &state).unwrap();

    assert_eq!(
        runtime.pending_teardowns().unwrap(),
        [] as [crate::usecase::session_teardown::PendingTeardown; 0]
    );
}

/// A Git runner that records whether the shared session lock was free at the
/// moment Git ran. `perform_create`/`perform_remove` must release the lock
/// before invoking Git, so a same-thread `try_lock` succeeds here.
struct LockProbeGit {
    runtime: std::sync::Weak<Mutex<SessionRuntime>>,
    observed_unlocked: Arc<std::sync::atomic::AtomicBool>,
}
impl GitRunner for LockProbeGit {
    fn run(&self, _: &Path, args: &[&str]) -> anyhow::Result<GitOutput> {
        materialize_fake_worktree(args, true)?;
        let runtime = self.runtime.upgrade().expect("runtime remains alive");
        self.observed_unlocked.store(
            runtime.try_lock().is_ok(),
            std::sync::atomic::Ordering::SeqCst,
        );
        Ok(checkout_validation_output(args).unwrap_or(GitOutput {
            success: true,
            stdout: String::new(),
            stderr: String::new(),
        }))
    }
}

/// A Git runner that poisons the shared session lock while it runs, so the
/// `finish_*` re-lock inside `perform_*` observes a poisoned lock.
struct PoisoningGit {
    runtime: std::sync::Weak<Mutex<SessionRuntime>>,
}
impl GitRunner for PoisoningGit {
    fn run(&self, _: &Path, args: &[&str]) -> anyhow::Result<GitOutput> {
        if let Some(output) = checkout_validation_output(args) {
            return Ok(output);
        }
        if let Some(runtime) = self.runtime.upgrade() {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _guard = runtime.lock().unwrap();
                panic!("poison the session lock mid Git effect");
            }));
        }
        Ok(GitOutput {
            success: true,
            stdout: String::new(),
            stderr: String::new(),
        })
    }
}

fn poison_lock(runtime: &Arc<Mutex<SessionRuntime>>) {
    let clone = Arc::clone(runtime);
    let _ = std::thread::spawn(move || {
        let _guard = clone.lock().unwrap();
        panic!("poison the session lock before begin");
    })
    .join();
}

#[test]
fn reconnect_during_create_replays_the_final_outcome() {
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    struct PausedGit {
        branch_started: mpsc::Sender<()>,
        release: mpsc::Receiver<()>,
        git: FakeSessionGit,
    }
    impl GitRunner for PausedGit {
        fn run(&self, repo: &Path, args: &[&str]) -> anyhow::Result<GitOutput> {
            if args.starts_with(&["branch", "--"]) {
                self.branch_started.send(())?;
                self.release.recv_timeout(Duration::from_secs(5))?;
            }
            self.git.run(repo, args)
        }
    }

    for success in [true, false] {
        let (_tmp, rt) = runtime(FakeSessionGit::ok());
        let runtime = Mutex::new(rt);
        let id = OperationId::new();
        let operation = id.to_string();
        let payload = json!({"name":"one"});

        std::thread::scope(|scope| {
            let (started_tx, started_rx) = mpsc::channel();
            let (release_tx, release_rx) = mpsc::channel();
            let git = PausedGit {
                branch_started: started_tx,
                release: release_rx,
                git: FakeSessionGit(success),
            };
            let create = |git: &dyn GitRunner| perform_create(&runtime, git, &operation, &payload);
            let writer = scope.spawn(move || create(&git));
            started_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            let retry = scope.spawn(move || create(&FakeSessionGit::fail()));
            let deadline = Instant::now() + Duration::from_secs(5);
            while runtime.lock().unwrap().create_locks[&id].strong_count() < 2 {
                assert!(!retry.is_finished() && Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(1));
            }
            release_tx.send(()).unwrap();

            let completed = writer.join().unwrap();
            let replay = retry.join().unwrap();
            if success {
                let expected = completed.unwrap();
                let replay = replay.unwrap();
                assert_eq!(replay.operation_id, expected.operation_id);
                assert_eq!(replay.body, expected.body);
            } else {
                let expected = completed.unwrap_err().safe_message();
                assert_eq!(replay, Err(SessionRuntimeError::DurableFailure(expected)));
            }
        });
    }
}

#[test]
fn perform_create_releases_the_session_lock_while_building_the_worktree() {
    let (_tmp, rt) = runtime(FakeSessionGit::ok());
    let runtime = Arc::new(Mutex::new(rt));
    let observed_unlocked = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let git = LockProbeGit {
        runtime: Arc::downgrade(&runtime),
        observed_unlocked: Arc::clone(&observed_unlocked),
    };
    let reply = perform_create(&runtime, &git, &operation(), &json!({"name":"one"})).unwrap();
    assert!(
        observed_unlocked.load(std::sync::atomic::Ordering::SeqCst),
        "the session lock must be released while `git worktree add` runs"
    );
    assert_eq!(reply.body["sessions"][0]["name"], "one");
}

#[test]
fn invalid_setup_config_rejects_new_creates_before_reservation_but_preserves_replay() {
    let (tmp, mut runtime) = runtime(FakeSessionGit::ok());
    let config = tmp.path().join(".usagi/config.toml");
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    let id = operation();
    let payload = json!({"name":"new-session"});
    let before = runtime.state().unwrap();
    for text in [
        "[session]\nsetup_commands = ['secret'",
        "[session]\nsetup_commands = ['secret']\n[session.cache_cleanup]\npaths = ['target']",
    ] {
        std::fs::write(&config, text).unwrap();
        let error = runtime.create(&id, &payload).unwrap_err();
        assert_eq!(error, SessionRuntimeError::InvalidSessionConfig);
        let message = error.safe_message();
        assert!(message.contains(".usagi/config.toml"));
        assert!(message.contains("session.cache_cleanup"));
        assert!(!message.contains("secret"));
        assert_eq!(runtime.state().unwrap(), before);
        assert!(!tmp.path().join(".usagi/sessions/new-session").exists());
    }
    std::fs::remove_file(&config).unwrap();
    let created = runtime.create(&id, &payload).unwrap();
    // A directory at the config path fails to read. Existing requests and
    // fork PRs do not need to admit new setup commands.
    std::fs::create_dir(&config).unwrap();
    assert_eq!(runtime.create(&id, &payload).unwrap().body, created.body);
    assert_eq!(
        runtime.create(&operation(), &payload).unwrap().body,
        created.body
    );
    assert_eq!(
        runtime
            .create(&operation(), &json!({"name":"blocked"}))
            .unwrap_err(),
        SessionRuntimeError::InvalidSessionConfig
    );
    runtime
        .create(
            &operation(),
            &json!({"name":"fork","skip_setup_commands":true}),
        )
        .unwrap();
}

#[test]
fn configured_setup_commands_run_in_order_without_holding_the_session_lock() {
    let temporary = tempfile::tempdir().unwrap();
    let repository = temporary.path().join("repository");
    std::fs::create_dir_all(repository.join(".usagi")).unwrap();
    std::fs::write(
        repository.join(".usagi/config.toml"),
        "[session]\nsetup_commands = [\"first\", \"  \", \"second\"]\n",
    )
    .unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let runtime_probe = Arc::new(Mutex::new(None));
    let observed_unlocked = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let runtime = Arc::new(Mutex::new(
        open_fixture_runtime(
            repository.clone(),
            &temporary.path().join("daemon"),
            DaemonGeneration::new(),
            FakeSessionGit::ok(),
            SetupSessionWorktreeIo {
                calls: Arc::clone(&calls),
                fail_on: None,
                after_command: None,
                runtime: Arc::clone(&runtime_probe),
                observed_unlocked: Arc::clone(&observed_unlocked),
            },
        )
        .unwrap(),
    ));
    *runtime_probe.lock().unwrap() = Some(Arc::downgrade(&runtime));

    let reply = perform_create(
        &runtime,
        &FakeSessionGit::ok(),
        &operation(),
        &json!({"name":"configured"}),
    )
    .unwrap();

    let session_root = repository.join(".usagi/sessions/configured");
    assert_eq!(
        *calls.lock().unwrap(),
        [
            (session_root.clone(), "first".into()),
            (session_root, "second".into())
        ]
    );
    assert!(observed_unlocked.load(Ordering::SeqCst));

    let skipped = perform_create(
        &runtime,
        &FakeSessionGit::ok(),
        &operation(),
        &json!({"name":"fork-pr","skip_setup_commands":true}),
    )
    .unwrap();
    assert_eq!(skipped.body["sessions"].as_array().unwrap().len(), 2);
    assert_eq!(
        calls.lock().unwrap().len(),
        2,
        "skip_setup_commands must bypass unsandboxed setup_commands"
    );
    assert_eq!(reply.body["sessions"][0]["lifecycle"], "available");
    assert!(reply.body["sessions"][0].get("setup_plan").is_none());
}

#[test]
fn create_and_setup_completion_refresh_the_fence_after_unrelated_mutations() {
    let temporary = tempfile::tempdir().unwrap();
    let repository = temporary.path().join("repository");
    std::fs::create_dir_all(repository.join(".usagi")).unwrap();
    std::fs::write(
        repository.join(".usagi/config.toml"),
        "[session]\nsetup_commands = [\"configured\"]\n",
    )
    .unwrap();
    let mut runtime = open_fixture_runtime(
        repository,
        &temporary.path().join("daemon"),
        DaemonGeneration::new(),
        FakeSessionGit::ok(),
        SetupSessionWorktreeIo {
            calls: Arc::new(Mutex::new(Vec::new())),
            fail_on: None,
            after_command: None,
            runtime: Arc::new(Mutex::new(None)),
            observed_unlocked: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        },
    )
    .unwrap();

    let first = pending_create(
        runtime
            .begin_create(CreateOrigin::Direct, &operation(), &json!({"name":"first"}))
            .unwrap(),
    )
    .unwrap();
    // Completing another session advances the workspace revision after the
    // first create captured its admission fence.
    runtime
        .handle(
            SessionAction::Create,
            &operation(),
            &json!({"name":"during-create"}),
        )
        .unwrap();
    let initializing = pending_initialize(runtime.finish_create(*first, Ok(())).unwrap()).unwrap();

    // The setup fence must likewise survive an unrelated lifecycle change
    // while the configured command is running.
    runtime
        .handle(
            SessionAction::Create,
            &operation(),
            &json!({"name":"during-setup"}),
        )
        .unwrap();
    runtime.finish_initialize(initializing, Ok(())).unwrap();

    let state = runtime.state().unwrap();
    assert_eq!(state.sessions.len(), 3);
    assert!(
        state
            .sessions
            .iter()
            .all(|session| session.lifecycle == SessionLifecycle::Available)
    );
}

#[test]
fn create_and_setup_completion_rejects_a_different_workspace_identity() {
    let temporary = tempfile::tempdir().unwrap();
    let repository = temporary.path().join("repository");
    std::fs::create_dir_all(repository.join(".usagi")).unwrap();
    std::fs::write(
        repository.join(".usagi/config.toml"),
        "[session]\nsetup_commands = [\"configured\"]\n",
    )
    .unwrap();
    let mut runtime = open_fixture_runtime(
        repository,
        &temporary.path().join("daemon"),
        DaemonGeneration::new(),
        FakeSessionGit::ok(),
        SetupSessionWorktreeIo {
            calls: Arc::new(Mutex::new(Vec::new())),
            fail_on: None,
            after_command: None,
            runtime: Arc::new(Mutex::new(None)),
            observed_unlocked: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        },
    )
    .unwrap();
    let create = pending_create(
        runtime
            .begin_create(
                CreateOrigin::Direct,
                &operation(),
                &json!({"name":"create"}),
            )
            .unwrap(),
    )
    .unwrap();
    let admitted_workspace_id = create.fence.workspace_id;
    let mut state = runtime.state().unwrap();
    let revision = state.state_revision;
    state.workspace_id = WorkspaceId::new();
    runtime.store.replace_if_revision(revision, &state).unwrap();
    assert!(matches!(
        runtime.finish_create(*create, Ok(())),
        Err(SessionRuntimeError::Storage)
    ));

    let mut state = runtime.state().unwrap();
    let revision = state.state_revision;
    state.workspace_id = admitted_workspace_id;
    runtime.store.replace_if_revision(revision, &state).unwrap();
    let create = pending_create(
        runtime
            .begin_create(
                CreateOrigin::Direct,
                &operation(),
                &json!({"name":"initialize"}),
            )
            .unwrap(),
    )
    .unwrap();
    let initialize = pending_initialize(runtime.finish_create(*create, Ok(())).unwrap()).unwrap();
    let mut state = runtime.state().unwrap();
    let revision = state.state_revision;
    state.workspace_id = WorkspaceId::new();
    runtime.store.replace_if_revision(revision, &state).unwrap();
    assert_eq!(
        runtime.finish_initialize(initialize, Ok(())).unwrap_err(),
        SessionRuntimeError::Storage
    );
}

#[test]
fn setup_failure_is_durable_and_does_not_skip_later_commands_or_replay() {
    let temporary = tempfile::tempdir().unwrap();
    let repository = temporary.path().join("repository");
    std::fs::create_dir_all(repository.join(".usagi")).unwrap();
    std::fs::write(
        repository.join(".usagi/config.toml"),
        "[session]\nsetup_commands = [\"fail\", \"fail\", \"after\"]\n",
    )
    .unwrap();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let runtime = Arc::new(Mutex::new(
        open_fixture_runtime(
            repository,
            &temporary.path().join("daemon"),
            DaemonGeneration::new(),
            FakeSessionGit::ok(),
            SetupSessionWorktreeIo {
                calls: Arc::clone(&calls),
                fail_on: Some("fail".into()),
                after_command: None,
                runtime: Arc::new(Mutex::new(None)),
                observed_unlocked: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            },
        )
        .unwrap(),
    ));
    let operation = operation();

    let error = perform_create(
        &runtime,
        &FakeSessionGit::ok(),
        &operation,
        &json!({"name":"failed-setup"}),
    )
    .unwrap_err();
    assert_eq!(
        error,
        SessionRuntimeError::DurableFailure(
            "cannot initialize session \"failed-setup\": setup command 1 failed. Check session.setup_commands in .usagi/config.toml before creating another session.".into()
        )
    );
    assert_eq!(
        calls
            .lock()
            .unwrap()
            .iter()
            .map(|(_, command)| command.as_str())
            .collect::<Vec<_>>(),
        ["fail", "fail", "after"]
    );
    let state = runtime.lock().unwrap().state().unwrap();
    assert_eq!(state.sessions[0].lifecycle, SessionLifecycle::Failed);
    assert_eq!(
        state.sessions[0].failure.as_ref().unwrap().stage,
        FailureStage::Initialize
    );
    assert_eq!(
        state.sessions[0].setup_plan.as_ref().unwrap().commands,
        ["fail", "fail", "after"]
    );
    let observed = runtime.lock().unwrap().session_lifecycles().unwrap();
    assert_eq!(observed[0].lifecycle, SessionLifecycle::Failed);
    assert!(observed[0].setup_plan.is_none());
    assert!(
        runtime.lock().unwrap().snapshot().unwrap()["sessions"][0]
            .get("setup_plan")
            .is_none()
    );

    assert!(matches!(
        perform_create(
            &runtime,
            &FakeSessionGit::ok(),
            &operation,
            &json!({"name":"failed-setup"}),
        ),
        Err(SessionRuntimeError::DurableFailure(_))
    ));
    assert_eq!(calls.lock().unwrap().len(), 3);
}

#[test]
fn restart_marks_an_interrupted_setup_as_an_initialize_failure() {
    let temporary = tempfile::tempdir().unwrap();
    let repository = temporary.path().join("repository");
    std::fs::create_dir_all(repository.join(".usagi")).unwrap();
    std::fs::write(
        repository.join(".usagi/config.toml"),
        "[session]\nsetup_commands = [\"non-idempotent\"]\n",
    )
    .unwrap();
    let daemon = temporary.path().join("daemon");
    let mut runtime = open_fixture_runtime(
        repository.clone(),
        &daemon,
        DaemonGeneration::new(),
        FakeSessionGit::ok(),
        SetupSessionWorktreeIo {
            calls: Arc::new(Mutex::new(Vec::new())),
            fail_on: None,
            after_command: None,
            runtime: Arc::new(Mutex::new(None)),
            observed_unlocked: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        },
    )
    .unwrap();
    let in_flight = pending_create(
        runtime
            .begin_create(
                CreateOrigin::Direct,
                &operation(),
                &json!({"name":"interrupted"}),
            )
            .unwrap(),
    )
    .unwrap();
    assert!(matches!(
        runtime.finish_create(*in_flight, Ok(())).unwrap(),
        SessionCreateCompletion::Initializing(_)
    ));
    drop(runtime);

    let reopened = open_fixture_runtime(
        repository,
        &daemon,
        DaemonGeneration::new(),
        FakeSessionGit::ok(),
        SetupSessionWorktreeIo {
            calls: Arc::new(Mutex::new(Vec::new())),
            fail_on: None,
            after_command: None,
            runtime: Arc::new(Mutex::new(None)),
            observed_unlocked: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        },
    )
    .unwrap();
    let state = reopened.state().unwrap();
    assert_eq!(state.sessions[0].lifecycle, SessionLifecycle::Failed);
    assert_eq!(
        state.sessions[0].failure.as_ref().unwrap().stage,
        FailureStage::Initialize
    );
}

/// A delegated create journals its origin, which is the only durable trace
/// that a session belongs to a composite operation whose dispatch may never
/// have happened. A plain `session_create` is complete on its own and is never
/// a recovery candidate — with or without a role (#611).
#[test]
fn only_delegated_creates_are_reported_for_recovery() {
    let (tmp, rt) = runtime(FakeSessionGit::ok());
    std::fs::write(
        tmp.path().join(".usagi/roles.toml"),
        r#"version = 1
[roles.coder]
summary = "Implement"
scopes = ["session"]
instructions = "code"
"#,
    )
    .unwrap();
    let runtime = Arc::new(Mutex::new(rt));
    let delegate = |operation: &str, payload| {
        perform_delegated_create(&runtime, &FakeSessionGit::ok(), operation, &payload).unwrap();
    };
    let create = |payload| {
        perform_create(&runtime, &FakeSessionGit::ok(), &operation(), &payload).unwrap();
    };

    let delegated = operation();
    delegate(&delegated, json!({"name":"triage"}));
    create(json!({"name":"plain"}));
    // A role-bearing create journals its role in the same key, so the recovery
    // pass must recognise the action and name as a prefix rather than by
    // whole-key equality — in both directions.
    let with_role = operation();
    delegate(&with_role, json!({"name":"triage-coder", "role":"coder"}));
    create(json!({"name":"plain-coder", "role":"coder"}));

    let candidates = runtime.lock().unwrap().delegated_sessions().unwrap();
    assert_eq!(
        candidates
            .iter()
            .map(|candidate| candidate.name.as_str())
            .collect::<Vec<_>>(),
        ["triage", "triage-coder"]
    );
    assert_eq!(candidates[0].operation_id.to_string(), delegated);
    assert_eq!(candidates[1].operation_id.to_string(), with_role);

    // A retry under the same operation replays the create instead of making a
    // second session.
    delegate(&delegated, json!({"name":"triage"}));
    assert_eq!(
        runtime.lock().unwrap().snapshot().unwrap()["sessions"]
            .as_array()
            .unwrap()
            .len(),
        4
    );
}

/// A session the journal does not explain is not a delegation.
///
/// Legacy adoption produces exactly that: an available session with no create
/// operation at all. Recovery must leave it alone rather than read the absence
/// of a journal entry as "nothing dispatched" and roll it back (#611).
#[test]
fn a_session_without_an_owning_operation_is_not_a_delegation_candidate() {
    let (_tmp, rt) = runtime(FakeSessionGit::ok());
    let mut state = rt.state().unwrap();
    let revision = state.state_revision;
    state.state_revision += 1;
    state.sessions.push(ManagedSession::adopt_available(
        "adopted".into(),
        Utc::now(),
    ));
    rt.store.replace_if_revision(revision, &state).unwrap();

    assert_eq!(
        rt.state().unwrap().sessions[0].lifecycle,
        SessionLifecycle::Available
    );
    assert_eq!(
        rt.delegated_sessions().unwrap(),
        [] as [crate::usecase::session_runtime::DelegatedCreate; 0]
    );
}

/// Compensating a delegated create undoes the branch too, so the same session
/// name can be delegated again (#611).
#[test]
fn compensating_a_delegated_create_undoes_the_branch_and_frees_the_name() {
    let (tmp, rt) = runtime(FakeSessionGit::ok());
    let runtime = Arc::new(Mutex::new(rt));
    perform_delegated_create(
        &runtime,
        &FakeSessionGit::ok(),
        &operation(),
        &json!({"name":"triage"}),
    )
    .unwrap();

    let session_root = tmp.path().join(STATE_DIR).join(SESSIONS_DIR).join("triage");
    std::fs::create_dir_all(&session_root).unwrap();
    write_linked_worktree_marker(tmp.path(), &session_root);
    let signal = TeardownSignal::new();
    perform_compensating_remove(&runtime, &signal, &operation(), "triage").unwrap();

    // The durable plan says: force, and take the branch with it.
    let pending = runtime.lock().unwrap().pending_teardowns().unwrap();
    assert_eq!(pending.len(), 1);
    assert!(pending[0].force);
    assert!(pending[0].delete_branch);
    assert!(pending[0].force_delete_branch);

    let git = RecordingGit::new();
    let calls = Arc::clone(&git.calls);
    let reports = drain_pending_teardowns(
        &SharedSessionTeardown::new(Arc::clone(&runtime)),
        &WorktreeTeardown::new(git, SystemSessionWorktreeIo::unreported()),
        &|| false,
    )
    .reports;
    assert_eq!(reports[0].effect_error, None);
    assert!(!session_root.exists());
    let calls = calls.lock().unwrap().clone();
    assert_eq!(
        calls.last().unwrap().1,
        vec!["branch", "-D", "--", "usagi/triage"]
    );
    // The branch is deleted from the repository root, never from the tree that
    // was just removed.
    assert_eq!(calls.last().unwrap().0, tmp.path());
    // The compensated session is gone, so it is no longer a recovery candidate.
    let candidates = || runtime.lock().unwrap().delegated_sessions().unwrap().len();
    assert_eq!(candidates(), 0);

    // The name is free again, and a plain create that reuses it belongs to the
    // user: the stale delegated journal entry must not make it a candidate.
    perform_create(
        &runtime,
        &FakeSessionGit::ok(),
        &operation(),
        &json!({"name":"triage"}),
    )
    .unwrap();
    assert_eq!(candidates(), 0);
}

/// Removing an available session safely deletes a fully merged branch.
#[test]
fn removing_an_available_session_safely_deletes_its_branch() {
    let (tmp, rt) = runtime(FakeSessionGit::ok());
    let runtime = Arc::new(Mutex::new(rt));
    perform_create(
        &runtime,
        &FakeSessionGit::ok(),
        &operation(),
        &json!({"name":"one"}),
    )
    .unwrap();
    let session_root = tmp.path().join(STATE_DIR).join(SESSIONS_DIR).join("one");
    std::fs::create_dir_all(&session_root).unwrap();
    write_linked_worktree_marker(tmp.path(), &session_root);
    let signal = TeardownSignal::new();
    perform_remove(&runtime, &signal, &operation(), &json!({"name":"one"})).unwrap();
    let pending = runtime.lock().unwrap().pending_teardowns().unwrap();
    assert!(pending[0].delete_branch);
    assert!(!pending[0].force_delete_branch);

    let git = RecordingGit::new();
    let calls = Arc::clone(&git.calls);
    drain_pending_teardowns(
        &SharedSessionTeardown::new(Arc::clone(&runtime)),
        &WorktreeTeardown::new(git, SystemSessionWorktreeIo::unreported()),
        &|| false,
    );
    assert!(calls.lock().unwrap().iter().any(|(repo, args)| {
        repo == tmp.path() && args == &["branch", "-d", "--", "usagi/one"]
    }));
}

#[test]
#[allow(clippy::too_many_lines)] // One recovery scenario proves safe failure, confirmed retry, and final cleanup.
fn removing_a_session_with_unmerged_commits_keeps_the_branch_and_failed_name() {
    struct UnmergedBranchGit {
        calls: Arc<Mutex<Vec<Vec<String>>>>,
    }
    impl GitRunner for UnmergedBranchGit {
        fn run(&self, _: &Path, args: &[&str]) -> anyhow::Result<GitOutput> {
            self.calls
                .lock()
                .unwrap()
                .push(args.iter().map(|arg| (*arg).to_owned()).collect());
            if let Some(output) = teardown_ref_output(args) {
                return Ok(output);
            }
            Ok(if args.get(..2) == Some(["branch", "-d"].as_slice()) {
                GitOutput {
                    success: false,
                    stdout: String::new(),
                    stderr: "error: the branch 'usagi/one' is not fully merged".into(),
                }
            } else {
                GitOutput {
                    success: true,
                    stdout: String::new(),
                    stderr: String::new(),
                }
            })
        }
    }

    let (tmp, rt) = runtime(FakeSessionGit::ok());
    let runtime = Arc::new(Mutex::new(rt));
    perform_create(
        &runtime,
        &FakeSessionGit::ok(),
        &operation(),
        &json!({"name":"one"}),
    )
    .unwrap();
    let session_root = tmp.path().join(STATE_DIR).join(SESSIONS_DIR).join("one");
    std::fs::create_dir_all(&session_root).unwrap();
    write_linked_worktree_marker(tmp.path(), &session_root);
    let signal = TeardownSignal::new();
    perform_remove(&runtime, &signal, &operation(), &json!({"name":"one"})).unwrap();

    let calls = Arc::new(Mutex::new(Vec::new()));
    let reports = drain_pending_teardowns(
        &SharedSessionTeardown::new(Arc::clone(&runtime)),
        &WorktreeTeardown::new(
            UnmergedBranchGit {
                calls: Arc::clone(&calls),
            },
            SystemSessionWorktreeIo::unreported(),
        ),
        &|| false,
    )
    .reports;

    assert!(
        reports[0]
            .effect_error
            .as_deref()
            .is_some_and(|error| error.contains("not fully merged"))
    );
    let state = runtime.lock().unwrap().state().unwrap();
    assert_eq!(state.sessions[0].name, "one");
    assert_eq!(state.sessions[0].lifecycle, SessionLifecycle::Failed);
    assert!(
        state.sessions[0]
            .failure
            .as_ref()
            .is_some_and(|failure| failure.summary.contains("not fully merged"))
    );
    assert!(
        calls
            .lock()
            .unwrap()
            .iter()
            .any(|args| { args == &["branch", "-d", "--", "usagi/one"] })
    );
    drop(state);

    perform_remove(
        &runtime,
        &signal,
        &operation(),
        &json!({
            "name":"one",
            "force":true,
            "force_delete_branch":true,
        }),
    )
    .unwrap();
    let reports = drain_pending_teardowns(
        &SharedSessionTeardown::new(Arc::clone(&runtime)),
        &WorktreeTeardown::new(
            UnmergedBranchGit {
                calls: Arc::clone(&calls),
            },
            SystemSessionWorktreeIo::unreported(),
        ),
        &|| false,
    )
    .reports;

    assert_eq!(reports[0].effect_error, None);
    assert_eq!(
        runtime.lock().unwrap().state().unwrap().sessions,
        [] as [usagi_core::domain::session_lifecycle::ManagedSession; 0]
    );
    assert!(
        calls
            .lock()
            .unwrap()
            .iter()
            .any(|args| { args == &["branch", "-D", "--", "usagi/one"] })
    );
}

#[test]
fn forced_branch_delete_requires_worktree_force() {
    let (_tmp, rt) = runtime(FakeSessionGit::ok());
    let runtime = Arc::new(Mutex::new(rt));
    perform_create(
        &runtime,
        &FakeSessionGit::ok(),
        &operation(),
        &json!({"name":"one"}),
    )
    .unwrap();

    let error = perform_remove(
        &runtime,
        &TeardownSignal::new(),
        &operation(),
        &json!({"name":"one", "force_delete_branch":true}),
    )
    .unwrap_err();

    assert_eq!(error, SessionRuntimeError::InvalidRequest);
    assert_eq!(
        runtime.lock().unwrap().state().unwrap().sessions[0].lifecycle,
        SessionLifecycle::Available
    );
}

#[test]
fn removing_a_failed_session_deletes_its_branch() {
    let (tmp, rt) = runtime(FakeSessionGit::ok());
    let runtime = Arc::new(Mutex::new(rt));
    perform_create(
        &runtime,
        &FakeSessionGit::ok(),
        &operation(),
        &json!({"name":"one"}),
    )
    .unwrap();
    {
        let runtime = runtime.lock().unwrap();
        let mut state = runtime.state().unwrap();
        let revision = state.state_revision;
        state.sessions[0].lifecycle = SessionLifecycle::Failed;
        state.sessions[0].failure = Some(Failure {
            stage: FailureStage::Create,
            summary: "create failed".into(),
        });
        runtime.store.replace_if_revision(revision, &state).unwrap();
    }
    let session_root = tmp.path().join(STATE_DIR).join(SESSIONS_DIR).join("one");
    std::fs::create_dir_all(&session_root).unwrap();
    write_linked_worktree_marker(tmp.path(), &session_root);

    let signal = TeardownSignal::new();
    perform_remove(&runtime, &signal, &operation(), &json!({"name":"one"})).unwrap();
    let pending = runtime.lock().unwrap().pending_teardowns().unwrap();
    assert!(pending[0].delete_branch);
    assert!(!pending[0].force_delete_branch);

    let git = RecordingGit::new();
    let calls = Arc::clone(&git.calls);
    let reports = drain_pending_teardowns(
        &SharedSessionTeardown::new(Arc::clone(&runtime)),
        &WorktreeTeardown::new(git, SystemSessionWorktreeIo::unreported()),
        &|| false,
    )
    .reports;

    assert_eq!(reports[0].effect_error, None);
    assert!(!session_root.exists());
    assert_eq!(
        runtime.lock().unwrap().state().unwrap().sessions,
        [] as [usagi_core::domain::session_lifecycle::ManagedSession; 0]
    );
    assert!(calls.lock().unwrap().iter().any(|(repo, args)| {
        repo == tmp.path() && args == &["branch", "-d", "--", "usagi/one"]
    }));
}

/// The branch deletion is part of the compensation, so its failure is a
/// teardown failure: the record stays diagnosable rather than being reported
/// as a clean rollback.
#[test]
fn a_failed_branch_deletion_fails_the_compensating_teardown() {
    /// Succeeds at removing the worktree and refuses to delete the branch.
    struct BranchLockedGit;
    impl GitRunner for BranchLockedGit {
        fn run(&self, _: &Path, args: &[&str]) -> anyhow::Result<GitOutput> {
            Ok(GitOutput {
                success: args[0] != "branch",
                stdout: String::new(),
                stderr: "error: cannot delete branch 'usagi/one' used by worktree".into(),
            })
        }
    }

    let tmp = tempfile::tempdir().unwrap();
    let session_root = tmp.path().join(STATE_DIR).join(SESSIONS_DIR).join("one");
    std::fs::create_dir_all(&session_root).unwrap();
    let data_home = tmp.path().join("daemon");
    std::fs::create_dir_all(&data_home).unwrap();
    let error = WorktreeTeardown::new(BranchLockedGit, SystemSessionWorktreeIo::unreported())
        .tear_down(&PendingTeardown {
            force: true,
            force_delete_branch: true,
            delete_branch: true,
            branch_scope: SessionBranchScope::SessionOnly,
            repository_root: tmp.path().to_path_buf(),
            data_home,
            session_container: tmp.path().join(STATE_DIR).join(SESSIONS_DIR),
            session_root,
            ..confined_teardown()
        })
        .unwrap_err();
    assert!(error.contains("git branch delete failed"), "{error}");
}

#[test]
fn perform_remove_accepts_without_touching_the_worktree_and_hands_it_to_the_worker() {
    let (tmp, rt) = runtime(FakeSessionGit::ok());
    let runtime = Arc::new(Mutex::new(rt));
    perform_create(
        &runtime,
        &FakeSessionGit::ok(),
        &operation(),
        &json!({"name":"one"}),
    )
    .unwrap();
    // Materialize a linked worktree so a teardown would have to invoke Git.
    let session_root = tmp.path().join(STATE_DIR).join(SESSIONS_DIR).join("one");
    std::fs::create_dir_all(&session_root).unwrap();
    write_linked_worktree_marker(tmp.path(), &session_root);
    let signal = TeardownSignal::new();

    let reply = perform_remove(&runtime, &signal, &operation(), &json!({"name":"one"})).unwrap();

    // The reply is the acceptance: the row is `deleting`, the tree is still
    // there, and the worker was woken.
    assert_eq!(reply.body["sessions"][0]["name"], "one");
    assert_eq!(reply.body["sessions"][0]["lifecycle"], "deleting");
    assert!(session_root.exists());
    assert!(signal.wait(std::time::Duration::from_millis(1)));

    // A row in a transient state is work only this daemon can finish, so the
    // workspace it belongs to must not be given back while it is there.
    assert!(runtime.lock().unwrap().has_unfinished_work().unwrap());

    // The pending teardown is derived from that durable state alone.
    let pending = runtime.lock().unwrap().pending_teardowns().unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].name, "one");
    assert_eq!(pending[0].session_root, session_root);

    // Draining it removes the tree and retires the record.
    let calls = Arc::new(AtomicUsize::new(0));
    let reports = drain_pending_teardowns(
        &SharedSessionTeardown::new(Arc::clone(&runtime)),
        &WorktreeTeardown::new(
            CountingGit {
                calls: Arc::clone(&calls),
            },
            SystemSessionWorktreeIo::unreported(),
        ),
        &|| false,
    )
    .reports;
    assert_eq!(reports[0].effect_error, None);
    assert_eq!(reports[0].finalize_error, None);
    // Checkout removal, registration removal, temporary branch inventory,
    // exact ref lookup, ancestry check and session branch deletion.
    assert_eq!(calls.load(Ordering::SeqCst), 6);
    assert!(!session_root.exists());
    assert_eq!(
        runtime.lock().unwrap().snapshot().unwrap()["sessions"]
            .as_array()
            .unwrap()
            .as_slice(),
        [] as [serde_json::Value; 0]
    );
    assert_eq!(
        runtime.lock().unwrap().pending_teardowns().unwrap(),
        [] as [crate::usecase::session_teardown::PendingTeardown; 0]
    );
}

#[test]
fn a_second_remove_of_a_deleting_session_returns_the_operation_already_in_flight() {
    let (_tmp, rt) = runtime(FakeSessionGit::ok());
    let runtime = Arc::new(Mutex::new(rt));
    perform_create(
        &runtime,
        &FakeSessionGit::ok(),
        &operation(),
        &json!({"name":"one"}),
    )
    .unwrap();
    let signal = TeardownSignal::new();
    let accepted = perform_remove(&runtime, &signal, &operation(), &json!({"name":"one"})).unwrap();

    // An in-flight managed removal never authorizes orphan purge.
    assert_eq!(
        perform_remove(
            &runtime,
            &signal,
            &operation(),
            &json!({"name":"one", "force":true, "purge_orphan":true}),
        ),
        Err(SessionRuntimeError::InvalidRequest)
    );
    // A retry with a fresh operation ID must not admit a second teardown.
    let again = perform_remove(&runtime, &signal, &operation(), &json!({"name":"one"})).unwrap();

    assert_eq!(again.operation_id, accepted.operation_id);
    assert_eq!(again.revision, accepted.revision);
    assert_eq!(
        runtime.lock().unwrap().pending_teardowns().unwrap().len(),
        1
    );
    assert_eq!(runtime.lock().unwrap().state().unwrap().operations.len(), 2);
}

/// Losing the accepted response does not widen the operation identity. The
/// exact force intent replays while the opposite intent conflicts, in both
/// directions, and the one admitted plan remains the only worktree effect.
#[test]
#[allow(clippy::too_many_lines)] // One scenario crosses accepted/restart/succeeded boundaries.
fn remove_force_is_part_of_the_durable_identity_before_and_after_restart() {
    for (first_force, conflicting_force) in [(false, true), (true, false)] {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join(".git")).unwrap();
        let state_dir = tmp.path().join("daemon");
        let runtime = Arc::new(Mutex::new(
            open_fixture_runtime(
                tmp.path().to_path_buf(),
                &state_dir,
                DaemonGeneration::new(),
                FakeSessionGit::ok(),
                SystemSessionWorktreeIo::unreported(),
            )
            .unwrap(),
        ));
        perform_create(
            &runtime,
            &FakeSessionGit::ok(),
            &operation(),
            &json!({"name":"one"}),
        )
        .unwrap();
        let session_root = tmp.path().join(STATE_DIR).join(SESSIONS_DIR).join("one");
        std::fs::create_dir_all(&session_root).unwrap();
        write_linked_worktree_marker(tmp.path(), &session_root);
        let operation = operation();
        let signal = TeardownSignal::new();
        let request = json!({"name":"one", "force":first_force});

        // Model response loss by discarding the first accepted reply.
        perform_remove(&runtime, &signal, &operation, &request).unwrap();
        let replayed = perform_remove(&runtime, &signal, &operation, &request).unwrap();
        assert_eq!(replayed.operation_id, operation);
        assert_eq!(replayed.body["sessions"][0]["lifecycle"], "deleting");
        assert_eq!(
            perform_remove(
                &runtime,
                &signal,
                &operation,
                &json!({"name":"one", "force":conflicting_force}),
            ),
            Err(SessionRuntimeError::IdempotencyConflict)
        );
        assert_eq!(
            runtime.lock().unwrap().pending_teardowns().unwrap().len(),
            1
        );

        // An accepted operation remains replayable after daemon restart;
        // the durable plan is still the only queued effect.
        drop(runtime);
        let runtime = Arc::new(Mutex::new(
            open_fixture_runtime(
                tmp.path().to_path_buf(),
                &state_dir,
                DaemonGeneration::new(),
                FakeSessionGit::ok(),
                SystemSessionWorktreeIo::unreported(),
            )
            .unwrap(),
        ));
        let after_accepted_restart =
            perform_remove(&runtime, &signal, &operation, &request).unwrap();
        assert_eq!(after_accepted_restart.operation_id, operation);
        assert_eq!(
            runtime.lock().unwrap().pending_teardowns().unwrap().len(),
            1
        );
        assert_eq!(
            perform_remove(
                &runtime,
                &signal,
                &operation,
                &json!({"name":"one", "force":conflicting_force}),
            ),
            Err(SessionRuntimeError::IdempotencyConflict)
        );

        let calls = Arc::new(AtomicUsize::new(0));
        drain_pending_teardowns(
            &SharedSessionTeardown::new(Arc::clone(&runtime)),
            &WorktreeTeardown::new(
                CountingGit {
                    calls: Arc::clone(&calls),
                },
                SystemSessionWorktreeIo::unreported(),
            ),
            &|| false,
        );
        assert_eq!(calls.load(Ordering::SeqCst), 6);
        let succeeded = perform_remove(&runtime, &signal, &operation, &request).unwrap();
        assert_eq!(succeeded.operation_id, operation);
        assert_eq!(calls.load(Ordering::SeqCst), 6);
        drop(runtime);

        // A terminal successful outcome also survives restart without a
        // replacement worktree effect.
        let restarted = Arc::new(Mutex::new(
            open_fixture_runtime(
                tmp.path().to_path_buf(),
                &state_dir,
                DaemonGeneration::new(),
                CountingGit {
                    calls: Arc::clone(&calls),
                },
                SystemSessionWorktreeIo::unreported(),
            )
            .unwrap(),
        ));
        let after_restart = perform_remove(&restarted, &signal, &operation, &request).unwrap();
        assert_eq!(after_restart.operation_id, operation);
        assert_eq!(calls.load(Ordering::SeqCst), 6);
        assert_eq!(
            perform_remove(
                &restarted,
                &signal,
                &operation,
                &json!({"name":"one", "force":conflicting_force}),
            ),
            Err(SessionRuntimeError::IdempotencyConflict)
        );
    }
}

#[test]
fn legacy_remove_keys_replay_only_while_the_delete_plan_proves_the_intent() {
    let (tmp, rt) = runtime(FakeSessionGit::ok());
    let runtime = Arc::new(Mutex::new(rt));
    perform_create(
        &runtime,
        &FakeSessionGit::ok(),
        &operation(),
        &json!({"name":"one"}),
    )
    .unwrap();
    let operation = operation();
    let signal = TeardownSignal::new();
    let request = json!({"name":"one", "force":true});
    perform_remove(&runtime, &signal, &operation, &request).unwrap();

    // Simulate a snapshot written before remove keys carried force/origin.
    {
        let runtime = runtime.lock().unwrap();
        let mut legacy = runtime.state().unwrap();
        let revision = legacy.state_revision;
        legacy.operations.last_mut().unwrap().semantic_key =
            semantic_key(SessionAction::Remove, "one");
        runtime
            .store
            .replace_if_revision(revision, &legacy)
            .unwrap();
    }
    assert!(perform_remove(&runtime, &signal, &operation, &request).is_ok());
    assert_eq!(
        perform_remove(
            &runtime,
            &signal,
            &operation,
            &json!({"name":"one", "force":false}),
        ),
        Err(SessionRuntimeError::IdempotencyConflict)
    );

    // The retained plan proves the same intent across restart too.
    let state_dir = tmp.path().join("daemon");
    drop(runtime);
    let restarted = Arc::new(Mutex::new(
        open_fixture_runtime(
            tmp.path().to_path_buf(),
            &state_dir,
            DaemonGeneration::new(),
            FakeSessionGit::ok(),
            SystemSessionWorktreeIo::unreported(),
        )
        .unwrap(),
    ));
    assert!(perform_remove(&restarted, &signal, &operation, &request).is_ok());

    drain_pending_teardowns(
        &SharedSessionTeardown::new(Arc::clone(&restarted)),
        &WorktreeTeardown::new(FakeSessionGit::ok(), SystemSessionWorktreeIo::unreported()),
        &|| false,
    );
    // Success retires the session and its plan. The legacy key can no longer
    // prove either force value, so both guesses fail closed.
    for force in [false, true] {
        assert_eq!(
            perform_remove(
                &restarted,
                &signal,
                &operation,
                &json!({"name":"one", "force":force}),
            ),
            Err(SessionRuntimeError::IdempotencyConflict)
        );
    }
}

#[test]
fn compensating_and_requested_removes_are_distinct_durable_intents() {
    let (_tmp, rt) = runtime(FakeSessionGit::ok());
    let runtime = Arc::new(Mutex::new(rt));
    perform_delegated_create(
        &runtime,
        &FakeSessionGit::ok(),
        &operation(),
        &json!({"name":"triage"}),
    )
    .unwrap();
    let operation = operation();
    let signal = TeardownSignal::new();
    perform_compensating_remove(&runtime, &signal, &operation, "triage").unwrap();

    assert_eq!(
        perform_remove(
            &runtime,
            &signal,
            &operation,
            &json!({"name":"triage", "force":true}),
        ),
        Err(SessionRuntimeError::IdempotencyConflict)
    );
    let state = runtime.lock().unwrap().state().unwrap();
    assert_eq!(state.operations.len(), 2);
    assert_eq!(
        state.operations[1].semantic_key,
        "remove:triage:origin=compensating:force=true:force_delete_branch=true"
    );
    assert!(
        state.sessions[0]
            .delete_plan
            .as_ref()
            .unwrap()
            .delete_branch
    );
}

#[test]
fn legacy_compensation_replay_requires_a_matching_session_and_forced_branch_delete_flags() {
    let (_tmp, rt) = runtime(FakeSessionGit::ok());
    let runtime = Arc::new(Mutex::new(rt));
    perform_delegated_create(
        &runtime,
        &FakeSessionGit::ok(),
        &operation(),
        &json!({"name":"triage"}),
    )
    .unwrap();
    let operation_id = operation();
    let signal = TeardownSignal::new();
    perform_compensating_remove(&runtime, &signal, &operation_id, "triage").unwrap();

    let mut state = runtime.lock().unwrap().state().unwrap();
    let mut legacy_operation = state.operations.last().unwrap().clone();
    legacy_operation.semantic_key = semantic_key(SessionAction::Remove, "triage");
    let requested_key = remove_semantic_key(RemoveKind::Compensating, "triage", true, true);
    assert!(remove_operation_matches(
        &state,
        &legacy_operation,
        RemoveKind::Compensating,
        "triage",
        true,
        true,
        &requested_key,
    ));

    let mut wrong_name_operation = legacy_operation.clone();
    wrong_name_operation.semantic_key = semantic_key(SessionAction::Remove, "missing");
    assert!(!remove_operation_matches(
        &state,
        &wrong_name_operation,
        RemoveKind::Compensating,
        "missing",
        true,
        true,
        &remove_semantic_key(RemoveKind::Compensating, "missing", true, true),
    ));
    let mut wrong_id_operation = legacy_operation.clone();
    wrong_id_operation.operation_id = OperationId::new();
    assert!(!remove_operation_matches(
        &state,
        &wrong_id_operation,
        RemoveKind::Compensating,
        "triage",
        true,
        true,
        &requested_key,
    ));

    let saved_plan = state.sessions[0].delete_plan.take();
    assert!(!remove_operation_matches(
        &state,
        &legacy_operation,
        RemoveKind::Compensating,
        "triage",
        true,
        true,
        &requested_key,
    ));
    state.sessions[0].delete_plan = saved_plan;

    let plan = state.sessions[0].delete_plan.as_mut().unwrap();
    plan.delete_branch = false;
    assert!(!remove_operation_matches(
        &state,
        &legacy_operation,
        RemoveKind::Compensating,
        "triage",
        true,
        true,
        &requested_key,
    ));
    let plan = state.sessions[0].delete_plan.as_mut().unwrap();
    plan.delete_branch = true;
    plan.force_delete_branch = false;
    assert!(!remove_operation_matches(
        &state,
        &legacy_operation,
        RemoveKind::Compensating,
        "triage",
        true,
        true,
        &requested_key,
    ));
}

#[test]
fn a_teardown_failure_records_the_reason_on_a_failed_row_and_frees_the_name_after_removal() {
    let (_tmp, rt) = runtime(FakeSessionGit::ok());
    let runtime = Arc::new(Mutex::new(rt));
    perform_create(
        &runtime,
        &FakeSessionGit::ok(),
        &operation(),
        &json!({"name":"one"}),
    )
    .unwrap();
    let signal = TeardownSignal::new();
    perform_remove(&runtime, &signal, &operation(), &json!({"name":"one"})).unwrap();

    let reports = drain_pending_teardowns(
        &SharedSessionTeardown::new(Arc::clone(&runtime)),
        &FailingTeardown,
        &|| false,
    )
    .reports;

    assert!(reports[0].effect_error.is_some());
    assert_eq!(reports[0].finalize_error, None);
    let listed = runtime.lock().unwrap().snapshot().unwrap();
    assert_eq!(listed["sessions"][0]["lifecycle"], "failed");
    let summary = listed["sessions"][0]["failure"]["summary"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(summary.contains("could not remove the session worktree \"one\""));
    assert!(summary.contains("contains modified or untracked files"));
    // The failed row still owns the name; removing it frees it again.
    assert_eq!(
        runtime.lock().unwrap().pending_teardowns().unwrap(),
        [] as [crate::usecase::session_teardown::PendingTeardown; 0]
    );
    perform_remove(&runtime, &signal, &operation(), &json!({"name":"one"})).unwrap();
    drain_pending_teardowns(
        &SharedSessionTeardown::new(Arc::clone(&runtime)),
        &WorktreeTeardown::new(FakeSessionGit::ok(), SystemSessionWorktreeIo::unreported()),
        &|| false,
    );
    assert!(
        perform_create(
            &runtime,
            &FakeSessionGit::ok(),
            &operation(),
            &json!({"name":"one"})
        )
        .is_ok()
    );
}

#[test]
fn an_interrupted_teardown_is_resumed_after_restart_instead_of_failing() {
    struct StopDuringRemoval(Arc<std::sync::atomic::AtomicBool>);
    impl GitRunner for StopDuringRemoval {
        fn run(&self, _: &Path, args: &[&str]) -> anyhow::Result<GitOutput> {
            assert!(args.starts_with(&["worktree", "remove"]));
            self.0.store(true, Ordering::Release);
            FakeSessionGit::ok().run(Path::new("."), args)
        }
    }

    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir(tmp.path().join(".git")).unwrap();
    let state_dir = tmp.path().join("daemon");
    let session_root = tmp.path().join(STATE_DIR).join(SESSIONS_DIR).join("one");
    let first = Arc::new(Mutex::new(
        open_fixture_runtime(
            tmp.path().to_path_buf(),
            &state_dir,
            DaemonGeneration::new(),
            FakeSessionGit::ok(),
            SystemSessionWorktreeIo::unreported(),
        )
        .unwrap(),
    ));
    perform_create(
        &first,
        &FakeSessionGit::ok(),
        &operation(),
        &json!({"name":"one"}),
    )
    .unwrap();
    std::fs::create_dir_all(&session_root).unwrap();
    std::fs::write(session_root.join("file"), "work").unwrap();
    let signal = TeardownSignal::new();
    perform_remove(&first, &signal, &operation(), &json!({"name":"one"})).unwrap();
    // The daemon shuts down while Git is removing the checkout. The
    // interrupted effect must not commit a failure or delete a branch.
    write_linked_worktree_marker(tmp.path(), &session_root);
    let shutdown = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let journal = SharedSessionTeardown::new(Arc::clone(&first));
    let admitted = journal.pending();
    let reports = drain_pending_teardowns(
        &journal,
        &WorktreeTeardown::new(
            StopDuringRemoval(Arc::clone(&shutdown)),
            SystemSessionWorktreeIo::unreported().with_shutdown(Arc::clone(&shutdown)),
        ),
        &|| shutdown.load(Ordering::Acquire),
    )
    .reports;
    assert!(shutdown.load(Ordering::Acquire));
    assert_eq!(
        reports,
        [] as [crate::usecase::session_teardown::TeardownReport; 0]
    );
    assert!(session_root.join("file").exists());
    assert_eq!(journal.pending(), admitted);
    drop(journal);
    drop(first);

    let restarted = Arc::new(Mutex::new(
        open_fixture_runtime(
            tmp.path().to_path_buf(),
            &state_dir,
            DaemonGeneration::new(),
            FakeSessionGit::ok(),
            SystemSessionWorktreeIo::unreported(),
        )
        .unwrap(),
    ));

    // Restart does not fail the interrupted delete: it is pending again.
    let listed = restarted.lock().unwrap().snapshot().unwrap();
    assert_eq!(listed["sessions"][0]["lifecycle"], "deleting");
    let pending = restarted.lock().unwrap().pending_teardowns().unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending, admitted.items);

    // The new daemon's worker completes the operation the previous
    // generation journaled.
    drain_pending_teardowns(
        &SharedSessionTeardown::new(Arc::clone(&restarted)),
        &WorktreeTeardown::new(FakeSessionGit::ok(), SystemSessionWorktreeIo::unreported()),
        &|| false,
    );
    assert!(!session_root.exists());
    assert_eq!(
        restarted.lock().unwrap().snapshot().unwrap()["sessions"]
            .as_array()
            .unwrap()
            .as_slice(),
        [] as [serde_json::Value; 0]
    );
}

#[test]
fn restart_rejects_persisted_path_names_without_touching_a_sentinel() {
    for name in [
        "/tmp/victim",
        "../victim",
        "nested/victim",
        "nested\\victim",
    ] {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join(".git")).unwrap();
        let state_dir = tmp.path().join("daemon");
        let mut runtime = open_fixture_runtime(
            tmp.path().to_path_buf(),
            &state_dir,
            DaemonGeneration::new(),
            FakeSessionGit::ok(),
            FakeSessionWorktreeIo {
                occupied: false,
                build_calls: Arc::new(AtomicUsize::new(0)),
            },
        )
        .unwrap();
        runtime
            .handle(SessionAction::Create, &operation(), &json!({"name":"one"}))
            .unwrap();
        let state_path = state_dir.join("sessions.json");
        let mut document: Value =
            serde_json::from_slice(&std::fs::read(&state_path).unwrap()).unwrap();
        document["state"]["sessions"][0]["name"] = Value::String(name.into());
        std::fs::write(&state_path, serde_json::to_vec(&document).unwrap()).unwrap();
        let sentinel = tmp.path().join("victim/sentinel");
        std::fs::create_dir_all(sentinel.parent().unwrap()).unwrap();
        std::fs::write(&sentinel, "keep").unwrap();
        drop(runtime);

        let git_calls = Arc::new(AtomicUsize::new(0));
        let reopened = open_fixture_runtime(
            tmp.path().to_path_buf(),
            &state_dir,
            DaemonGeneration::new(),
            CountingGit {
                calls: Arc::clone(&git_calls),
            },
            SystemSessionWorktreeIo::unreported(),
        );

        assert!(matches!(reopened, Err(SessionRuntimeError::Storage)));
        assert!(sentinel.exists(), "malicious persisted name was {name}");
        assert_eq!(git_calls.load(Ordering::SeqCst), 0);
    }
}

#[cfg(unix)]
#[test]
fn real_teardown_rejects_a_symlinked_session_ancestor_with_zero_effect() {
    use std::os::unix::fs::symlink;

    let tmp = tempfile::tempdir().unwrap();
    let repository = tmp.path().join("repository");
    let data_home = tmp.path().join("data");
    let victim_session = tmp.path().join("victim/one");
    std::fs::create_dir_all(repository.join(STATE_DIR)).unwrap();
    std::fs::create_dir_all(&data_home).unwrap();
    std::fs::create_dir_all(&victim_session).unwrap();
    let sentinel = victim_session.join("sentinel");
    std::fs::write(&sentinel, "keep").unwrap();
    let container = repository.join(STATE_DIR).join(SESSIONS_DIR);
    symlink(tmp.path().join("victim"), &container).unwrap();
    let git_calls = Arc::new(AtomicUsize::new(0));
    let teardown = PendingTeardown {
        session_id: SessionId::new(),
        operation_id: OperationId::new(),
        name: "one".into(),
        repository_root: repository,
        data_home,
        session_container: container.clone(),
        session_root: container.join("one"),
        force: true,
        delete_branch: false,
        branch_scope: SessionBranchScope::SessionOnly,
        branch_name: None,
        force_delete_branch: false,
        merged_head_oid: None,
    };

    let result = WorktreeTeardown::new(
        CountingGit {
            calls: Arc::clone(&git_calls),
        },
        SystemSessionWorktreeIo::unreported(),
    )
    .tear_down(&teardown);

    assert!(result.unwrap_err().contains("symlinked session ancestor"));
    assert!(sentinel.exists());
    assert_eq!(git_calls.load(Ordering::SeqCst), 0);
}

#[test]
fn protected_roots_are_never_valid_teardown_targets() {
    let repository = Path::new("/repository");
    let data_home = Path::new("/data");
    assert!(protected_teardown_target(repository, repository, data_home));
    assert!(protected_teardown_target(data_home, repository, data_home));
    assert!(protected_teardown_target(
        Path::new("/"),
        repository,
        data_home
    ));
    assert!(!protected_teardown_target(
        Path::new("/repository/.usagi/sessions/one"),
        repository,
        data_home,
    ));
}

#[test]
fn teardown_confinement_errors_have_zero_git_and_filesystem_effects() {
    let git_calls = Arc::new(AtomicUsize::new(0));
    let remove_calls = Arc::new(AtomicUsize::new(0));

    let mut invalid_name = confined_teardown();
    invalid_name.name = "../victim".into();
    let mut mismatched_shape = confined_teardown();
    mismatched_shape.session_root = PathBuf::from("/repo");

    let cases = [
        (invalid_name, ConfinementIo::new(Arc::clone(&remove_calls))),
        (
            mismatched_shape,
            ConfinementIo::new(Arc::clone(&remove_calls)),
        ),
        {
            let mut io = ConfinementIo::new(Arc::clone(&remove_calls));
            io.canonical.insert(PathBuf::from("/repo"), None);
            (confined_teardown(), io)
        },
        {
            let mut io = ConfinementIo::new(Arc::clone(&remove_calls));
            io.canonical.insert(PathBuf::from("/data"), None);
            (confined_teardown(), io)
        },
        {
            let mut io = ConfinementIo::new(Arc::clone(&remove_calls));
            io.canonical
                .insert(PathBuf::from("/repo/.usagi/sessions"), None);
            (confined_teardown(), io)
        },
        {
            let mut io = ConfinementIo::new(Arc::clone(&remove_calls));
            io.canonical.insert(
                PathBuf::from("/repo/.usagi/sessions"),
                Some(PathBuf::from("/escape")),
            );
            (confined_teardown(), io)
        },
        {
            let mut io = ConfinementIo::new(Arc::clone(&remove_calls));
            io.canonical.insert(
                PathBuf::from("/data"),
                Some(PathBuf::from("/repo/.usagi/sessions")),
            );
            (confined_teardown(), io)
        },
        {
            let mut io = ConfinementIo::new(Arc::clone(&remove_calls));
            io.occupied = true;
            io.canonical
                .insert(PathBuf::from("/repo/.usagi/sessions/one"), None);
            (confined_teardown(), io)
        },
        {
            let mut io = ConfinementIo::new(Arc::clone(&remove_calls));
            io.occupied = true;
            io.canonical.insert(
                PathBuf::from("/repo/.usagi/sessions/one"),
                Some(PathBuf::from("/victim")),
            );
            (confined_teardown(), io)
        },
    ];

    for (teardown, io) in cases {
        assert!(
            WorktreeTeardown::new(
                CountingGit {
                    calls: Arc::clone(&git_calls),
                },
                io,
            )
            .tear_down(&teardown)
            .is_err()
        );
    }
    assert_eq!(git_calls.load(Ordering::SeqCst), 0);
    assert_eq!(remove_calls.load(Ordering::SeqCst), 0);
}

#[test]
fn teardown_confinement_preserves_absent_target_idempotency() {
    let remove_calls = Arc::new(AtomicUsize::new(0));
    let io_contract = ConfinementIo::new(Arc::clone(&remove_calls));
    io_contract
        .prepare_repository(Path::new("/unused"))
        .unwrap();
    assert!(!io_contract.is_repo_root(Path::new("/unused")));
    assert!(!io_contract.is_linked_worktree(Path::new("/unused")));
    io_contract
        .build_session_tree(
            &FakeSessionGit::ok(),
            Path::new("/source"),
            Path::new("/destination"),
            "branch",
            None,
        )
        .unwrap();
    WorktreeTeardown::new(FakeSessionGit::ok(), io_contract)
        .tear_down(&confined_teardown())
        .unwrap();
    assert_eq!(remove_calls.load(Ordering::SeqCst), 1);

    let mut occupied = ConfinementIo::new(Arc::clone(&remove_calls));
    occupied.occupied = true;
    WorktreeTeardown::new(FakeSessionGit::ok(), occupied)
        .tear_down(&confined_teardown())
        .unwrap();
    assert_eq!(remove_calls.load(Ordering::SeqCst), 2);
}

#[test]
fn finalizing_a_teardown_twice_reports_durable_truth_without_a_stale_write() {
    let (_tmp, rt) = runtime(FakeSessionGit::ok());
    let runtime = Arc::new(Mutex::new(rt));
    perform_create(
        &runtime,
        &FakeSessionGit::ok(),
        &operation(),
        &json!({"name":"one"}),
    )
    .unwrap();
    let signal = TeardownSignal::new();
    perform_remove(&runtime, &signal, &operation(), &json!({"name":"one"})).unwrap();
    let pending = runtime.lock().unwrap().pending_teardowns().unwrap()[0].clone();

    let completed = runtime
        .lock()
        .unwrap()
        .finish_teardown(&pending, Ok(()))
        .unwrap();
    // The record is gone, so a duplicate finalization is a no-op that
    // reports the current state rather than writing a stale outcome.
    let repeated = runtime
        .lock()
        .unwrap()
        .finish_teardown(&pending, Ok(()))
        .unwrap();

    assert_eq!(repeated.revision, completed.revision);
    assert_eq!(
        repeated.body["sessions"].as_array().unwrap().as_slice(),
        [] as [serde_json::Value; 0]
    );
}

#[test]
fn the_shared_teardown_journal_reports_an_unavailable_session_owner() {
    let (_tmp, rt) = runtime(FakeSessionGit::ok());
    let shared = Arc::new(Mutex::new(rt));
    perform_create(
        &shared,
        &FakeSessionGit::ok(),
        &operation(),
        &json!({"name":"one"}),
    )
    .unwrap();
    let signal = TeardownSignal::new();
    perform_remove(&shared, &signal, &operation(), &json!({"name":"one"})).unwrap();
    let journal = SharedSessionTeardown::new(Arc::clone(&shared));
    let pending = journal.pending();
    assert!(!pending.incomplete);
    assert_eq!(pending.items.len(), 1);
    poison_lock(&shared);

    // A poisoned session lock leaves the record `Deleting`, so the next
    // drain retries it instead of losing the teardown.
    assert_eq!(
        journal.finish(&pending.items[0], Ok(())),
        Err("session lifecycle owner is unavailable".into())
    );
    assert!(journal.pending().incomplete);
}

#[test]
fn perform_create_and_remove_replay_a_completed_operation_under_the_lock() {
    let (_tmp, rt) = runtime(FakeSessionGit::ok());
    let runtime = Arc::new(Mutex::new(rt));
    let create_op = operation();
    let created = perform_create(
        &runtime,
        &FakeSessionGit::ok(),
        &create_op,
        &json!({"name":"one"}),
    )
    .unwrap();
    let replayed_create = perform_create(
        &runtime,
        &FakeSessionGit::ok(),
        &create_op,
        &json!({"name":"one"}),
    )
    .unwrap();
    assert_eq!(created.body, replayed_create.body);

    let signal = TeardownSignal::new();
    let remove_op = operation();
    perform_remove(&runtime, &signal, &remove_op, &json!({"name":"one"})).unwrap();
    drain_pending_teardowns(
        &SharedSessionTeardown::new(Arc::clone(&runtime)),
        &WorktreeTeardown::new(FakeSessionGit::ok(), SystemSessionWorktreeIo::unreported()),
        &|| false,
    );
    let replayed_remove =
        perform_remove(&runtime, &signal, &remove_op, &json!({"name":"one"})).unwrap();
    assert!(replayed_remove.body.get("sessions").is_some());
}

#[test]
fn perform_create_maps_a_poisoned_session_lock_to_storage() {
    // Poisoned before begin: the first re-lock fails.
    let (_tmp, rt) = runtime(FakeSessionGit::ok());
    let shared = Arc::new(Mutex::new(rt));
    poison_lock(&shared);
    assert!(matches!(
        perform_create(
            &shared,
            &FakeSessionGit::ok(),
            &operation(),
            &json!({"name":"one"})
        ),
        Err(SessionRuntimeError::Storage)
    ));

    // Poisoned mid-build: begin succeeds, the finish re-lock fails.
    let (_tmp, rt) = runtime(FakeSessionGit::ok());
    let shared = Arc::new(Mutex::new(rt));
    let git = PoisoningGit {
        runtime: Arc::downgrade(&shared),
    };
    assert!(matches!(
        perform_create(&shared, &git, &operation(), &json!({"name":"one"})),
        Err(SessionRuntimeError::Storage)
    ));
}

#[test]
fn perform_remove_maps_a_poisoned_session_lock_to_storage() {
    // The admission is the only lock this path takes, so a poisoned session
    // lock is the one way it fails without reaching the reducer.
    let (_tmp, rt) = runtime(FakeSessionGit::ok());
    let shared = Arc::new(Mutex::new(rt));
    poison_lock(&shared);

    assert!(matches!(
        perform_remove(
            &shared,
            &TeardownSignal::new(),
            &operation(),
            &json!({"name":"one"})
        ),
        Err(SessionRuntimeError::Storage)
    ));
}

#[test]
fn perform_create_preserves_initializing_state_when_setup_poisons_the_owner() {
    let (temp, mut runtime) = runtime(FakeSessionGit::ok());
    std::fs::write(
        temp.path().join(".usagi/config.toml"),
        "[session]\nsetup_commands = [\"setup\"]\n",
    )
    .unwrap();
    let probe = Arc::new(Mutex::new(None));
    runtime.io = Arc::new(SetupSessionWorktreeIo {
        calls: Arc::new(Mutex::new(Vec::new())),
        fail_on: None,
        after_command: Some(poison_lock),
        runtime: Arc::clone(&probe),
        observed_unlocked: Arc::new(std::sync::atomic::AtomicBool::new(false)),
    });
    let state_path = fixture_state_path(&runtime);
    let runtime = Arc::new(Mutex::new(runtime));
    *probe.lock().unwrap() = Some(Arc::downgrade(&runtime));
    assert_eq!(
        perform_create(
            &runtime,
            &FakeSessionGit::ok(),
            &operation(),
            &json!({"name":"pending"})
        ),
        Err(SessionRuntimeError::Storage)
    );
    let store = DaemonLifecycleStore::new(state_path.parent().unwrap());
    let state = store.load().unwrap().unwrap();
    assert_eq!(state.sessions[0].lifecycle, SessionLifecycle::Initializing);
    assert_eq!(
        state.sessions[0].setup_plan.as_ref().unwrap().commands,
        ["setup"]
    );
}

// 1 つの決定表を分けると読み手が追う状態が増えるため、この関数はまとめて置く。
#[allow(clippy::too_many_lines)]
#[test]
fn production_logic_coverage_contract() {
    let path = Path::new("/fake");
    let failing_io = FailingSessionWorktreeIo;
    failing_io.prepare_repository(path).unwrap();
    assert!(!failing_io.path_occupied(path));
    assert_eq!(failing_io.canonical_path(path), Some(path.into()));
    assert!(!failing_io.is_repo_root(path));
    assert!(!failing_io.is_linked_worktree(path));
    failing_io
        .build_session_tree(&FakeSessionGit::ok(), path, path, "branch", None)
        .unwrap();
    let fake_io = FakeSessionWorktreeIo {
        occupied: false,
        build_calls: Arc::new(AtomicUsize::new(0)),
    };
    assert_eq!(fake_io.canonical_path(path), Some(path.into()));
    assert!(fake_io.is_linked_worktree(path));
    fake_io
        .remove_session_tree(&FakeSessionGit::ok(), path, false)
        .unwrap();
    PoisoningGit {
        runtime: std::sync::Weak::new(),
    }
    .run(path, &[])
    .unwrap();

    let messages = [
        (
            SessionRuntimeError::InvalidRequest,
            "invalid session request",
        ),
        (
            SessionRuntimeError::InvalidOperation,
            "invalid operation identity",
        ),
        (
            SessionRuntimeError::DuplicateOperation,
            "operation identity conflicts with an existing request",
        ),
        (
            SessionRuntimeError::IdempotencyConflict,
            "operation id was reused with a different request",
        ),
        (
            SessionRuntimeError::AgentFailure {
                code: ErrorCode::Internal,
                message: "agent".into(),
            },
            "agent",
        ),
        (
            SessionRuntimeError::ScopeUnavailable,
            "session scope is not available",
        ),
        (
            SessionRuntimeError::PermissionDenied,
            "caller did not create the target session",
        ),
        (SessionRuntimeError::UnknownSession, "session was not found"),
        (
            SessionRuntimeError::Rejected,
            "could not create the session worktree; see the daemon log for details",
        ),
        (
            SessionRuntimeError::Storage,
            "daemon could not persist session lifecycle state",
        ),
        // A delegation failure reports the dispatch refusal it wraps; the
        // reconcile state travels in `details`, not in the message.
        (
            SessionRuntimeError::Delegation(DelegationFailure {
                code: ErrorCode::Unavailable,
                message: "dispatch runtime executable is unavailable".into(),
                session_id: SessionId::new(),
                run_operation_id: OperationId::new().to_string(),
                reconcile: DelegationReconcile::Compensated,
            }),
            "dispatch runtime executable is unavailable",
        ),
    ];
    for (error, expected) in messages {
        assert_eq!(error.safe_message(), expected);
    }
    assert_eq!(
        worktree_failure_detail("\u{1}"),
        "Git rejected workspace creation"
    );
    assert_eq!(
        session_name(&json!({"name": ""})),
        Err(SessionRuntimeError::InvalidRequest)
    );
    assert_eq!(session_name(&json!({"label": "alias"})), Ok("alias".into()));
    assert_eq!(
        WorktreeTeardown::new(FakeSessionGit::ok(), FailingSessionWorktreeIo).tear_down(
            &PendingTeardown {
                session_id: SessionId::new(),
                operation_id: OperationId::new(),
                name: "one".into(),
                repository_root: PathBuf::from("/repo"),
                data_home: PathBuf::from("/data"),
                session_container: PathBuf::from("/repo/.usagi/sessions"),
                session_root: PathBuf::from("/repo/.usagi/sessions/one"),
                force: false,
                delete_branch: false,
                branch_scope: SessionBranchScope::SessionOnly,
                branch_name: None,
                force_delete_branch: false,
                merged_head_oid: None,
            }
        ),
        Err("injected remove failure".into())
    );

    let (tmp, mut runtime) = runtime(FakeSessionGit::ok());
    let state = runtime.state().unwrap();
    // A daemon holding several workspaces routes by this identity, so it is
    // readable without resolving a scope first.
    assert_eq!(runtime.workspace_id().unwrap(), state.workspace_id);
    assert_eq!(
        runtime.resolve_root_scope(WorkspaceId::new(), runtime.root_worktree_id()),
        Err(SessionRuntimeError::ScopeUnavailable)
    );
    let create = runtime
        .handle(
            SessionAction::Create,
            &operation(),
            &json!({"name":"scope"}),
        )
        .unwrap();
    let session_id = create.body["sessions"][0]["session_id"]
        .as_str()
        .and_then(|value| SessionId::parse(value).ok())
        .unwrap();
    let scope = runtime.session_scope_by_id(session_id).unwrap();
    assert_eq!(
        scope.path,
        tmp.path().join(STATE_DIR).join(SESSIONS_DIR).join("scope")
    );
    assert_eq!(
        runtime.session_scope_by_id(SessionId::new()),
        Err(SessionRuntimeError::UnknownSession)
    );
    assert_eq!(
        runtime
            .resolve_root_scope(state.workspace_id, runtime.root_worktree_id())
            .unwrap(),
        tmp.path()
    );

    let remove_operation = operation();
    runtime
        .handle(
            SessionAction::Remove,
            &remove_operation,
            &json!({"name":"scope"}),
        )
        .unwrap();
    runtime
        .handle(
            SessionAction::Remove,
            &remove_operation,
            &json!({"name":"scope"}),
        )
        .unwrap();

    let _ = runtime
        .begin_create(
            CreateOrigin::Direct,
            &operation(),
            &json!({"name":"unfinished"}),
        )
        .unwrap();
    let current = runtime.state().unwrap();
    let journal = current.operations.last().unwrap();
    assert_eq!(
        runtime.replay(&current, journal),
        Err(SessionRuntimeError::DurableFailure(
            "session operation did not complete; explicit recovery required".into()
        ))
    );
}

// 1 つの決定表を分けると読み手が追う状態が増えるため、この関数はまとめて置く。
#[allow(clippy::too_many_lines)]
#[test]
fn status_projects_each_git_state_and_failure() {
    use ScriptedGitResult::Output;

    let tmp = tempfile::tempdir().unwrap();
    let git = ScriptedGit::new([
        Output {
            success: true,
            stdout: "",
            stderr: "",
        },
        Output {
            success: true,
            stdout: "",
            stderr: "",
        },
        Output {
            success: true,
            stdout: "",
            stderr: "",
        },
        Output {
            success: true,
            stdout: "main\n",
            stderr: "",
        },
        Output {
            success: true,
            stdout: " M file\n",
            stderr: "",
        },
        Output {
            success: true,
            stdout: "usagi/dirty\n",
            stderr: "",
        },
        Output {
            success: false,
            stdout: "",
            stderr: "",
        },
        Output {
            success: true,
            stdout: "",
            stderr: "",
        },
        Output {
            success: true,
            stdout: "usagi/synced\n",
            stderr: "",
        },
        Output {
            success: true,
            stdout: "",
            stderr: "",
        },
        Output {
            success: true,
            stdout: "",
            stderr: "",
        },
        Output {
            success: true,
            stdout: "usagi/local\n",
            stderr: "",
        },
        Output {
            success: false,
            stdout: "",
            stderr: "",
        },
    ]);
    let mut runtime = open_fixture_runtime(
        tmp.path().join("repository"),
        &tmp.path().join("daemon"),
        DaemonGeneration::new(),
        git,
        FakeSessionWorktreeIo {
            occupied: false,
            build_calls: Arc::new(AtomicUsize::new(0)),
        },
    )
    .unwrap();
    for name in ["dirty", "synced", "local"] {
        runtime
            .handle(SessionAction::Create, &operation(), &json!({"name": name}))
            .unwrap();
    }
    let reply = runtime
        .handle(SessionAction::Status, &operation(), &json!({}))
        .unwrap();
    assert!(reply.body["sessions"][0]["parent_session_id"].is_null());
    assert_eq!(reply.body["sessions"][0]["worktrees"][0]["status"], "dirty");
    assert_eq!(
        reply.body["sessions"][1]["worktrees"][0]["status"],
        "synced"
    );
    assert_eq!(reply.body["sessions"][2]["worktrees"][0]["status"], "local");

    let tmp = tempfile::tempdir().unwrap();
    let mut runtime = open_fixture_runtime(
        tmp.path().join("repository"),
        &tmp.path().join("daemon"),
        DaemonGeneration::new(),
        ScriptedGit::new([Output {
            success: false,
            stdout: "",
            stderr: "",
        }]),
        FakeSessionWorktreeIo {
            occupied: false,
            build_calls: Arc::new(AtomicUsize::new(0)),
        },
    )
    .unwrap();
    assert_eq!(
        runtime.handle(SessionAction::Status, &operation(), &json!({})),
        Err(SessionRuntimeError::Storage)
    );

    let tmp = tempfile::tempdir().unwrap();
    let mut runtime = open_fixture_runtime(
        tmp.path().join("repository"),
        &tmp.path().join("daemon"),
        DaemonGeneration::new(),
        ScriptedGit::new([
            Output {
                success: true,
                stdout: "",
                stderr: "",
            },
            Output {
                success: true,
                stdout: "main\n",
                stderr: "",
            },
            Output {
                success: false,
                stdout: "",
                stderr: "",
            },
            Output {
                success: true,
                stdout: "usagi/one\n",
                stderr: "",
            },
            Output {
                success: false,
                stdout: "",
                stderr: "",
            },
        ]),
        FakeSessionWorktreeIo {
            occupied: false,
            build_calls: Arc::new(AtomicUsize::new(0)),
        },
    )
    .unwrap();
    runtime
        .handle(SessionAction::Create, &operation(), &json!({"name":"one"}))
        .unwrap();
    assert_eq!(
        runtime.handle(SessionAction::Status, &operation(), &json!({})),
        Err(SessionRuntimeError::Storage)
    );

    let tmp = tempfile::tempdir().unwrap();
    let mut runtime = open_fixture_runtime(
        tmp.path().join("repository"),
        &tmp.path().join("daemon"),
        DaemonGeneration::new(),
        ScriptedGit::new([ScriptedGitResult::Error, ScriptedGitResult::Error]),
        FakeSessionWorktreeIo {
            occupied: false,
            build_calls: Arc::new(AtomicUsize::new(0)),
        },
    )
    .unwrap();
    assert!(matches!(
        runtime.handle(
            SessionAction::Create,
            &operation(),
            &json!({"name":"error"})
        ),
        Err(SessionRuntimeError::SessionWorkspaceCreationFailed { .. })
    ));
    assert_eq!(
        runtime.handle(SessionAction::Status, &operation(), &json!({})),
        Err(SessionRuntimeError::Storage)
    );
}

#[test]
fn unowned_reconcile_is_a_noop() {
    let tmp = tempfile::tempdir().unwrap();
    let repository = tmp.path().join("repository");
    let state_dir = tmp.path().join("daemon");
    let mut runtime = open_fixture_runtime(
        repository,
        &state_dir,
        DaemonGeneration::new(),
        FakeSessionGit::ok(),
        SystemSessionWorktreeIo::unreported(),
    )
    .unwrap();
    let mut state = runtime.state().unwrap();
    let mut unowned =
        ManagedSession::new_creating("unowned".into(), OperationId::new(), Utc::now());
    unowned.operation_id = None;
    state.sessions.push(unowned);
    let revision = state.state_revision;
    state.state_revision += 1;
    runtime.store.replace_if_revision(revision, &state).unwrap();
    runtime.reconcile().unwrap();
}

#[test]
fn shared_teardown_reports_storage_failure() {
    let (tmp, runtime) = runtime(FakeSessionGit::ok());
    let shared = Arc::new(Mutex::new(runtime));
    std::fs::write(tmp.path().join("daemon/sessions.json"), "not json").unwrap();
    let pending = PendingTeardown {
        session_id: SessionId::new(),
        operation_id: OperationId::new(),
        name: "missing".into(),
        repository_root: tmp.path().into(),
        data_home: tmp.path().into(),
        session_container: tmp.path().join(STATE_DIR).join(SESSIONS_DIR),
        session_root: tmp.path().join("missing"),
        force: false,
        delete_branch: false,
        branch_scope: SessionBranchScope::SessionOnly,
        branch_name: None,
        force_delete_branch: false,
        merged_head_oid: None,
    };
    let journal = SharedSessionTeardown::new(shared);
    let drain = drain_pending_teardowns(&journal, &FailingTeardown, &|| false);
    assert_eq!(
        drain.reports,
        [] as [crate::usecase::session_teardown::TeardownReport; 0]
    );
    assert!(drain.retry_required);
    assert_eq!(
        journal.finish(&pending, Ok(())),
        Err("daemon could not persist session lifecycle state".into())
    );
}

#[test]
fn status_git_observations_run_without_the_session_owner_lock() {
    struct ObservingGit<'a>(&'a Mutex<SessionRuntime>, AtomicUsize);
    impl GitRunner for ObservingGit<'_> {
        fn run(&self, _: &Path, _: &[&str]) -> anyhow::Result<GitOutput> {
            let owner = self
                .0
                .try_lock()
                .expect("Git must run outside the session owner lock");
            assert!(owner.workspace_id().is_ok());
            self.1.fetch_add(1, Ordering::SeqCst);
            Ok(GitOutput {
                success: true,
                stdout: "main\n".into(),
                stderr: String::new(),
            })
        }
    }
    let temp = tempfile::tempdir().unwrap();
    let mut runtime = open_fixture_runtime(
        temp.path().join("repository"),
        &temp.path().join("daemon"),
        DaemonGeneration::new(),
        FakeSessionGit::ok(),
        FakeSessionWorktreeIo {
            occupied: false,
            build_calls: Arc::new(AtomicUsize::new(0)),
        },
    )
    .unwrap();
    runtime
        .handle(
            SessionAction::Create,
            &operation(),
            &json!({"name":"sample"}),
        )
        .unwrap();
    let runtime = Mutex::new(runtime);
    let git = ObservingGit(&runtime, AtomicUsize::new(0));
    let reply = perform_status(&runtime, &git, &operation()).unwrap();
    assert_eq!(reply.body["sessions"][0]["name"], "sample");
    assert_eq!(git.1.load(Ordering::SeqCst), 4);
}

#[test]
fn status_git_io_failures_preserve_the_durable_session_state() {
    let (temp, mut runtime) = runtime(FakeSessionGit::ok());
    runtime
        .handle(
            SessionAction::Create,
            &operation(),
            &json!({"name":"sample"}),
        )
        .unwrap();
    let state_path = temp.path().join("daemon/sessions.json");
    let before = std::fs::read(&state_path).unwrap();
    let runtime = Mutex::new(runtime);

    // Base branch, worktree status, worktree branch and ancestry each perform
    // independent Git IO. An unavailable command must not yield partial status
    // or mutate the lifecycle snapshot captured before observation.
    for failed_command in 0..4 {
        let git = ScriptedGit::new(
            (0..failed_command)
                .map(|_| ScriptedGitResult::Output {
                    success: true,
                    stdout: "main\n",
                    stderr: "",
                })
                .chain(std::iter::once(ScriptedGitResult::Error)),
        );
        assert_eq!(
            perform_status(&runtime, &git, &operation()),
            Err(SessionRuntimeError::Storage)
        );
        assert_eq!(git.results.lock().unwrap().len(), 0);
        assert_eq!(std::fs::read(&state_path).unwrap(), before);
    }
}

#[test]
fn status_refuses_an_unavailable_owner_before_git_without_rewriting_state() {
    for poisoned in [false, true] {
        let (temp, runtime) = runtime(FakeSessionGit::ok());
        let state_path = temp.path().join("daemon/sessions.json");
        let runtime = Arc::new(Mutex::new(runtime));
        if poisoned {
            poison_lock(&runtime);
        } else {
            std::fs::write(&state_path, "corrupt lifecycle state").unwrap();
        }
        let before = std::fs::read(&state_path).unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let git = CountingGit {
            calls: Arc::clone(&calls),
        };

        assert_eq!(
            perform_status(&runtime, &git, &operation()),
            Err(SessionRuntimeError::Storage)
        );
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert_eq!(std::fs::read(&state_path).unwrap(), before);
    }
}

/// Keep reads available while refusing the real store's next write lock.
/// Every failed lifecycle transition must leave the serialized state intact.
fn with_lifecycle_writes_blocked<T>(
    runtime: &mut SessionRuntime,
    action: impl FnOnce(&mut SessionRuntime) -> T,
) -> T {
    let state = fixture_state_path(runtime);
    let lock = state.with_file_name(".lock");
    let before = std::fs::read(&state).unwrap();
    std::fs::remove_file(&lock).unwrap();
    std::fs::create_dir(&lock).unwrap();
    let result = action(runtime);
    assert_eq!(std::fs::read(&state).unwrap(), before);
    std::fs::remove_dir(&lock).unwrap();
    std::fs::write(&lock, "").unwrap();
    result
}

#[test]
fn lifecycle_reservation_write_failures_leave_create_and_remove_retryable() {
    let (_temp, mut runtime) = runtime(FakeSessionGit::ok());
    let create = operation();
    let payload = json!({"name":"retryable"});
    let error = with_lifecycle_writes_blocked(&mut runtime, |runtime| {
        runtime
            .begin_create(CreateOrigin::Direct, &create, &payload)
            .err()
            .expect("a reservation requires a writable lifecycle store")
    });
    assert_eq!(error, SessionRuntimeError::Rejected);
    runtime
        .handle(SessionAction::Create, &create, &payload)
        .unwrap();

    let remove = operation();
    let error = with_lifecycle_writes_blocked(&mut runtime, |runtime| {
        runtime
            .begin_remove(RemoveKind::Requested, &remove, &payload, None)
            .err()
            .expect("removal must be durably admitted before worktree teardown")
    });
    assert_eq!(error, SessionRuntimeError::Rejected);
    runtime
        .begin_remove(RemoveKind::Requested, &remove, &payload, None)
        .unwrap();
    let pending = runtime.pending_teardowns().unwrap().pop().unwrap();
    for outcome in [Ok(()), Err("checkout is locked".into())] {
        let error = with_lifecycle_writes_blocked(&mut runtime, |runtime| {
            runtime.finish_teardown(&pending, outcome).unwrap_err()
        });
        assert_eq!(error, SessionRuntimeError::Storage);
        assert_eq!(
            runtime.pending_teardowns().unwrap(),
            std::slice::from_ref(&pending)
        );
    }
    runtime.finish_teardown(&pending, Ok(())).unwrap();
    assert_eq!(runtime.state().unwrap().sessions, [] as [ManagedSession; 0]);
}

#[test]
fn lifecycle_create_completion_write_failure_keeps_the_reservation() {
    let (_temp, mut runtime) = runtime(FakeSessionGit::ok());
    let pending = pending_create(
        runtime
            .begin_create(
                CreateOrigin::Direct,
                &operation(),
                &json!({"name":"pending"}),
            )
            .unwrap(),
    )
    .unwrap();
    let error = with_lifecycle_writes_blocked(&mut runtime, |runtime| {
        runtime
            .finish_create(*pending, Ok(()))
            .err()
            .expect("a successful effect still requires a durable completion")
    });
    assert_eq!(error, SessionRuntimeError::Storage);
    assert_eq!(
        runtime.state().unwrap().sessions[0].lifecycle,
        SessionLifecycle::Creating
    );
    runtime.reconcile().unwrap();
    assert_eq!(
        runtime.state().unwrap().sessions[0].lifecycle,
        SessionLifecycle::Failed
    );
}

#[test]
fn lifecycle_setup_completion_write_failure_keeps_initialization_recoverable() {
    let (temp, mut runtime) = runtime(FakeSessionGit::ok());
    std::fs::write(
        temp.path().join(".usagi/config.toml"),
        "[session]\nsetup_commands = [\"setup\"]\n",
    )
    .unwrap();
    let pending = pending_create(
        runtime
            .begin_create(
                CreateOrigin::Direct,
                &operation(),
                &json!({"name":"pending"}),
            )
            .unwrap(),
    )
    .unwrap();
    let initializing =
        pending_initialize(runtime.finish_create(*pending, Ok(())).unwrap()).unwrap();
    let error = with_lifecycle_writes_blocked(&mut runtime, |runtime| {
        runtime.finish_initialize(initializing, Ok(())).unwrap_err()
    });
    assert_eq!(error, SessionRuntimeError::Storage);
    assert_eq!(
        runtime.state().unwrap().sessions[0].lifecycle,
        SessionLifecycle::Initializing
    );
    let error = with_lifecycle_writes_blocked(&mut runtime, SessionRuntime::reconcile).unwrap_err();
    assert_eq!(error, SessionRuntimeError::Storage);
    runtime.reconcile().unwrap();
    let state = runtime.state().unwrap();
    assert_eq!(state.sessions[0].lifecycle, SessionLifecycle::Failed);
    assert_eq!(
        state.sessions[0].failure.as_ref().unwrap().stage,
        FailureStage::Initialize
    );
}

#[test]
fn startup_refuses_corrupt_current_state_without_replacing_its_bytes() {
    let (temp, runtime) = runtime(FakeSessionGit::ok());
    let state = fixture_state_path(&runtime);
    drop(runtime);
    std::fs::write(&state, "corrupt current lifecycle").unwrap();

    let error = open_fixture_runtime(
        temp.path().into(),
        &temp.path().join("daemon"),
        DaemonGeneration::new(),
        FakeSessionGit::ok(),
        SystemSessionWorktreeIo::unreported(),
    )
    .err()
    .expect("corrupt current state must not be replaced by an empty workspace");
    assert_eq!(error, SessionRuntimeError::Storage);
    assert_eq!(
        std::fs::read_to_string(state).unwrap(),
        "corrupt current lifecycle"
    );
}

#[test]
fn a_teardown_without_its_journal_entry_cannot_commit_an_unfenced_outcome() {
    let (_temp, mut runtime) = runtime(FakeSessionGit::ok());
    let payload = json!({"name":"retained"});
    runtime
        .handle(SessionAction::Create, &operation(), &payload)
        .unwrap();
    runtime
        .begin_remove(RemoveKind::Requested, &operation(), &payload, None)
        .unwrap();
    let pending = runtime.pending_teardowns().unwrap().pop().unwrap();
    let mut state = runtime.state().unwrap();
    let revision = state.state_revision;
    // Old snapshots may retain the deleting session after its journal row was
    // lost. Its identity alone cannot authorize a completion from this worker.
    state
        .operations
        .retain(|entry| entry.operation_id != pending.operation_id);
    state.state_revision += 1;
    runtime.store.replace_if_revision(revision, &state).unwrap();
    let before = std::fs::read(fixture_state_path(&runtime)).unwrap();

    for outcome in [Ok(()), Err("late worker failure".into())] {
        let reply = runtime.finish_teardown(&pending, outcome).unwrap();
        assert_eq!(reply.revision, state.state_revision);
        assert_eq!(std::fs::read(fixture_state_path(&runtime)).unwrap(), before);
        assert_eq!(
            runtime.state().unwrap().sessions[0].lifecycle,
            SessionLifecycle::Deleting
        );
    }
}

#[test]
fn startup_refuses_corrupt_legacy_state_without_creating_a_replacement() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("repository");
    std::fs::create_dir_all(root.join(".git")).unwrap();
    let legacy = project_data_dir(&root).join("lifecycle-state.json");
    std::fs::create_dir_all(legacy.parent().unwrap()).unwrap();
    std::fs::write(&legacy, "corrupt legacy lifecycle").unwrap();
    let daemon = temp.path().join("daemon");
    let error = open_fixture_runtime(
        root,
        &daemon,
        DaemonGeneration::new(),
        FakeSessionGit::ok(),
        SystemSessionWorktreeIo::unreported(),
    )
    .err()
    .expect("corrupt legacy state must not be replaced by an empty workspace");
    assert_eq!(error, SessionRuntimeError::Storage);
    assert_eq!(
        std::fs::read_to_string(legacy).unwrap(),
        "corrupt legacy lifecycle"
    );
    assert!(!daemon.join("sessions.json").exists());
}

#[test]
fn startup_refuses_unreadable_repository_metadata_without_rewriting_sessions() {
    for blocked in [".gitignore", ".usagi/sessions"] {
        let (temp, runtime) = runtime(FakeSessionGit::ok());
        let state = fixture_state_path(&runtime);
        let before = std::fs::read(&state).unwrap();
        drop(runtime);
        let path = temp.path().join(blocked);
        // A directory cannot be read as ignore text; a file cannot be scanned
        // as the session container. Neither failure permits forgetting state.
        if blocked == ".gitignore" {
            std::fs::create_dir(&path).unwrap();
        } else {
            std::fs::write(&path, "occupied session container").unwrap();
        }
        let error = open_fixture_runtime(
            temp.path().into(),
            &temp.path().join("daemon"),
            DaemonGeneration::new(),
            FakeSessionGit::ok(),
            SystemSessionWorktreeIo::unreported(),
        )
        .err()
        .expect("unreadable repository metadata must fail startup");
        assert_eq!(error, SessionRuntimeError::Storage);
        assert_eq!(std::fs::read(&state).unwrap(), before);
    }
}

#[test]
fn startup_requires_a_writable_lock_for_initialization_and_root_identity() {
    let temp = tempfile::tempdir().unwrap();
    let repository = temp.path().join("repository");
    std::fs::create_dir_all(repository.join(".git")).unwrap();
    let daemon = temp.path().join("daemon");
    std::fs::create_dir_all(daemon.join(".lock")).unwrap();
    let error = open_fixture_runtime(
        repository.clone(),
        &daemon,
        DaemonGeneration::new(),
        FakeSessionGit::ok(),
        SystemSessionWorktreeIo::unreported(),
    )
    .err()
    .expect("initialization must obtain the lifecycle write lock");
    assert_eq!(error, SessionRuntimeError::Storage);
    assert!(!daemon.join("sessions.json").exists());
    std::fs::remove_dir(daemon.join(".lock")).unwrap();
    let mut runtime = open_fixture_runtime(
        repository.clone(),
        &daemon,
        DaemonGeneration::new(),
        FakeSessionGit::ok(),
        SystemSessionWorktreeIo::unreported(),
    )
    .unwrap();
    let error = with_lifecycle_writes_blocked(&mut runtime, |_| {
        open_fixture_runtime(
            repository,
            &daemon,
            DaemonGeneration::new(),
            FakeSessionGit::ok(),
            SystemSessionWorktreeIo::unreported(),
        )
        .err()
        .expect("root identity must be checked under the lifecycle write lock")
    });
    assert_eq!(error, SessionRuntimeError::Storage);
}

#[test]
fn lifecycle_orphan_adoption_write_failures_preserve_the_unowned_directory() {
    let (temp, mut runtime) = runtime(FakeSessionGit::ok());
    let orphan = temp.path().join(".usagi/sessions/orphan");
    std::fs::create_dir_all(&orphan).unwrap();
    std::fs::write(orphan.join("user-data"), "retain me").unwrap();
    let error = with_lifecycle_writes_blocked(&mut runtime, |runtime| {
        runtime
            .begin_create(
                CreateOrigin::Direct,
                &operation(),
                &json!({"name":"orphan"}),
            )
            .err()
            .expect("an occupied path must be adopted durably before reporting its recovery state")
    });
    assert_eq!(error, SessionRuntimeError::Storage);
    let error =
        with_lifecycle_writes_blocked(&mut runtime, SessionRuntime::reconcile_orphan_worktrees)
            .unwrap_err();
    assert_eq!(error, SessionRuntimeError::Storage);
    assert_eq!(
        std::fs::read_to_string(orphan.join("user-data")).unwrap(),
        "retain me"
    );
    runtime.reconcile_orphan_worktrees().unwrap();
    let state = runtime.state().unwrap();
    assert_eq!(state.sessions[0].name, "orphan");
    assert_eq!(
        state.sessions[0].failure.as_ref().unwrap().stage,
        FailureStage::Integrity
    );
}

#[test]
fn perform_removal_identity_and_orphan_diagnosis_release_the_session_lock_before_git() {
    let (tmp, rt) = runtime(FakeSessionGit::ok());
    let runtime = Arc::new(Mutex::new(rt));
    perform_create(
        &runtime,
        &FakeSessionGit::ok(),
        &operation(),
        &json!({"name":"one"}),
    )
    .unwrap();

    let observed_unlocked = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let probe = LockProbeGit {
        runtime: Arc::downgrade(&runtime),
        observed_unlocked: Arc::clone(&observed_unlocked),
    };
    let (session_id, _) = perform_removal_identity(&runtime, &probe, "one").unwrap();
    assert_eq!(
        session_id,
        runtime.lock().unwrap().session_id("one").unwrap()
    );
    assert!(observed_unlocked.load(std::sync::atomic::Ordering::SeqCst));
    assert_eq!(
        perform_removal_identity(&runtime, &probe, "missing"),
        Err(SessionRuntimeError::UnknownSession)
    );

    // Occupied orphan path during perform_create inspects git outside runtime.lock().
    let orphan_path = tmp.path().join(STATE_DIR).join(SESSIONS_DIR).join("orphan");
    std::fs::create_dir_all(&orphan_path).unwrap();
    write_linked_worktree_marker(tmp.path(), &orphan_path);
    observed_unlocked.store(false, std::sync::atomic::Ordering::SeqCst);
    let err =
        perform_create(&runtime, &probe, &operation(), &json!({"name":"orphan"})).unwrap_err();
    assert!(matches!(err, SessionRuntimeError::OrphanRecoveryBlocked(_)));
    assert!(observed_unlocked.load(std::sync::atomic::Ordering::SeqCst));

    // Removing the adopted integrity orphan inspects git outside runtime.lock().
    runtime.lock().unwrap().git = SharedGit(Arc::new(Mutex::new(Box::new(LockProbeGit {
        runtime: Arc::downgrade(&runtime),
        observed_unlocked: Arc::clone(&observed_unlocked),
    }))));
    observed_unlocked.store(false, std::sync::atomic::Ordering::SeqCst);
    let signal = TeardownSignal::new();
    let _ = perform_remove(&runtime, &signal, &operation(), &json!({"name":"orphan"}));
    assert!(observed_unlocked.load(std::sync::atomic::Ordering::SeqCst));

    poison_lock(&runtime);
    assert_eq!(
        perform_removal_identity(&runtime, &FakeSessionGit::ok(), "one"),
        Err(SessionRuntimeError::Storage)
    );
}

struct MultiRepoIo {
    fail_repos: bool,
}

impl SessionWorktreeIo for MultiRepoIo {
    fn canonical_path(&self, path: &Path) -> Option<PathBuf> {
        Some(path.to_path_buf())
    }
    /// Only the session an orphan inspection is pointed at exists on disk.
    fn path_occupied(&self, path: &Path) -> bool {
        path.ends_with(".usagi/sessions/orphan")
    }
    fn is_repo_root(&self, path: &Path) -> bool {
        matches!(
            path.file_name().and_then(std::ffi::OsStr::to_str),
            Some("svc-a" | "svc-b")
        )
    }
    fn is_linked_worktree(&self, _: &Path) -> bool {
        true
    }
    fn workspace_repositories(&self, _: &Path) -> anyhow::Result<Vec<PathBuf>> {
        if self.fail_repos {
            anyhow::bail!("cannot list workspace repositories");
        }
        Ok(vec![PathBuf::from("svc-a"), PathBuf::from("svc-b")])
    }
    fn build_session_tree(
        &self,
        _: &dyn GitRunner,
        _: &Path,
        _: &Path,
        _: &str,
        _: Option<&str>,
    ) -> anyhow::Result<()> {
        Ok(())
    }
    fn run_setup_command(&self, _: &Path, _: &str) -> anyhow::Result<()> {
        Ok(())
    }
    fn remove_session_tree(&self, _: &dyn GitRunner, _: &Path, _: bool) -> anyhow::Result<()> {
        Ok(())
    }
    fn report_effect(&self, message: &str) {
        MULTI_REPO_REPORTS.with_borrow_mut(|reports| reports.push(message.to_owned()));
    }
}

thread_local! {
    /// What [`MultiRepoIo`] was told a session effect overrode or skipped. The teardown
    /// reports on the thread that runs it, so each test reads only its own
    /// reports however many tests share the fake.
    static MULTI_REPO_REPORTS: std::cell::RefCell<Vec<String>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// Git as it answers for a locked worktree: one `--force` is refused, and the
/// second one decides.
struct LockedWorktreeGit {
    calls: RecordingCalls,
    override_succeeds: bool,
}

impl LockedWorktreeGit {
    fn new(override_succeeds: bool) -> Self {
        Self {
            calls: Arc::new(Mutex::new(Vec::new())),
            override_succeeds,
        }
    }

    fn removals(&self) -> Vec<(PathBuf, Vec<String>)> {
        self.calls.lock().unwrap().clone()
    }
}

impl GitRunner for LockedWorktreeGit {
    fn run(&self, repo: &Path, args: &[&str]) -> anyhow::Result<GitOutput> {
        if let Some(probe) = nested_repository_probe_output(args) {
            return Ok(probe);
        }
        self.calls.lock().unwrap().push((
            repo.into(),
            args.iter().map(|arg| (*arg).to_owned()).collect(),
        ));
        let overriding = args.iter().filter(|arg| **arg == "--force").count() == 2;
        let (success, stderr) = if overriding && self.override_succeeds {
            (true, "")
        } else if overriding {
            (false, "fatal: failed to delete the administrative files")
        } else {
            (
                false,
                "fatal: cannot remove a locked working tree;\nuse 'remove -f -f' to override or unlock first",
            )
        };
        Ok(GitOutput {
            success,
            stdout: String::new(),
            stderr: stderr.to_owned(),
        })
    }
}

fn removal(repo: &str, flags: &[&str], worktree: &str) -> (PathBuf, Vec<String>) {
    let mut args = vec!["worktree", "remove"];
    args.extend(flags);
    args.extend(["--", worktree]);
    (
        PathBuf::from(repo),
        args.into_iter().map(str::to_owned).collect(),
    )
}

#[test]
fn a_forced_teardown_overrides_a_locked_registration() {
    let session = "/repo/.usagi/sessions/one";
    let mut teardown = confined_teardown();

    // Not forced, the lock is the answer: no override is attempted.
    let git = LockedWorktreeGit::new(true);
    let refusal =
        remove_teardown_tree(&git, &MultiRepoIo { fail_repos: false }, &teardown).unwrap_err();
    assert!(refusal.contains("locked working tree"), "{refusal}");
    assert_eq!(
        git.removals(),
        [removal("/repo/svc-a", &[], &format!("{session}/svc-a"))]
    );
    assert!(MULTI_REPO_REPORTS.with_borrow(Vec::is_empty));

    // Forced, every repository of the mirror gets the same override.
    teardown.force = true;
    let git = LockedWorktreeGit::new(true);
    remove_teardown_tree(&git, &MultiRepoIo { fail_repos: false }, &teardown).unwrap();
    let mut expected = Vec::new();
    for name in ["svc-a", "svc-b"] {
        let (repo, worktree) = (format!("/repo/{name}"), format!("{session}/{name}"));
        expected.push(removal(&repo, &["--force"], &worktree));
        expected.push(removal(&repo, &["--force", "--force"], &worktree));
    }
    assert_eq!(git.removals(), expected);
    let reports = MULTI_REPO_REPORTS.take();
    assert_eq!(
        reports,
        ["svc-a", "svc-b"].map(|name| format!(
            "forced session removal overrides git for {session}/{name}: \
             git worktree remove failed: fatal: cannot remove a locked working tree;\n\
             use 'remove -f -f' to override or unlock first"
        ))
    );

    // The single-repository layout takes the same path through its one owner.
    let io = FakeSessionWorktreeIo {
        occupied: false,
        build_calls: Arc::new(AtomicUsize::new(0)),
    };
    let git = LockedWorktreeGit::new(true);
    remove_teardown_tree(&git, &io, &teardown).unwrap();
    assert_eq!(
        git.removals(),
        [
            removal("/repo", &["--force"], session),
            removal("/repo", &["--force", "--force"], session),
        ]
    );

    // An override Git still refuses is the teardown's failure.
    let git = LockedWorktreeGit::new(false);
    let failure = remove_teardown_tree(&git, &io, &teardown).unwrap_err();
    assert!(failure.contains("administrative files"), "{failure}");
}

#[test]
fn multi_repo_workspace_status_and_teardown_cover_all_nested_repositories() {
    let tmp = tempfile::tempdir().unwrap();
    let state_dir = tmp.path().join("daemon");
    let rt = open_fixture_runtime(
        tmp.path().to_path_buf(),
        &state_dir,
        DaemonGeneration::new(),
        FakeSessionGit::ok(),
        MultiRepoIo { fail_repos: false },
    )
    .unwrap();
    let runtime = Arc::new(Mutex::new(rt));
    perform_create(
        &runtime,
        &FakeSessionGit::ok(),
        &operation(),
        &json!({"name":"one"}),
    )
    .unwrap();

    let git = RecordingGit::new();
    let reply = perform_status(&runtime, &git, &operation()).unwrap();
    let worktrees = reply.body["sessions"][0]["worktrees"].as_array().unwrap();
    assert_eq!(worktrees.len(), 2);

    let mut teardown = confined_teardown();
    teardown.delete_branch = true;
    teardown.branch_scope = SessionBranchScope::IncludeTemporary;
    let teardown_git = RecordingGit::new();
    let calls = Arc::clone(&teardown_git.calls);
    WorktreeTeardown::new(teardown_git, MultiRepoIo { fail_repos: false })
        .tear_down(&teardown)
        .unwrap();
    let recorded = calls.lock().unwrap();
    for owner in ["/repo/svc-a", "/repo/svc-b"] {
        assert!(recorded.iter().any(|(repo, args)| {
            repo == Path::new(owner)
                && args
                    == &[
                        "for-each-ref",
                        "--format=%(refname)",
                        "refs/heads/usagi-tmp/one/",
                    ]
        }));
    }
    drop(recorded);

    assert!(
        remove_teardown_tree(
            &FakeSessionGit::ok(),
            &MultiRepoIo { fail_repos: true },
            &teardown,
        )
        .is_err()
    );
    assert!(
        remove_teardown_tree(
            &FakeSessionGit::fail(),
            &MultiRepoIo { fail_repos: false },
            &teardown,
        )
        .is_err()
    );
    assert!(
        delete_teardown_branch(
            &FakeSessionGit::ok(),
            &MultiRepoIo { fail_repos: true },
            &teardown,
        )
        .is_err()
    );

    let failing_rt = open_fixture_runtime(
        tmp.path().to_path_buf(),
        &state_dir,
        DaemonGeneration::new(),
        FakeSessionGit::ok(),
        MultiRepoIo { fail_repos: true },
    )
    .unwrap();
    let failing_runtime = Arc::new(Mutex::new(failing_rt));
    assert_eq!(
        perform_status(&failing_runtime, &FakeSessionGit::ok(), &operation()),
        Err(SessionRuntimeError::Storage)
    );
    assert_eq!(
        perform_create(
            &runtime,
            &FakeSessionGit::ok(),
            &operation(),
            &json!({"name": "bad/name"}),
        ),
        Err(SessionRuntimeError::InvalidRequest)
    );
    assert_eq!(
        perform_remove(
            &runtime,
            &TeardownSignal::new(),
            &operation(),
            &json!({"name": "bad/name"}),
        ),
        Err(SessionRuntimeError::InvalidRequest)
    );
}

/// One scripted answer: the repository or worktree directory name, the Git
/// subcommand, and its stdout (`None` fails the command).
type GitRow = (&'static str, &'static str, Option<&'static str>);

/// Answers per repository, so a Multi-Repo fixture can make its repositories
/// disagree. Commands without a row succeed with no output.
struct TableGit {
    rows: Vec<GitRow>,
    calls: RecordingCalls,
}

impl TableGit {
    fn new(rows: Vec<GitRow>) -> Self {
        Self {
            rows,
            calls: Arc::new(Mutex::new(Vec::new())),
        }
    }
}

impl GitRunner for TableGit {
    fn run(&self, cwd: &Path, args: &[&str]) -> anyhow::Result<GitOutput> {
        // A `probe` row scripts Git's refusal of that nested directory's `.git`
        // entry; without one the entry is a repository. The probe is not
        // recorded, so `calls` lists only what was then run in a repository.
        if let Some(accepted) = nested_repository_probe_output(args) {
            let scripted = self
                .rows
                .iter()
                .find(|(repository, command, _)| cwd.ends_with(repository) && *command == "probe");
            return match scripted {
                None => Ok(accepted),
                Some((_, _, None)) => anyhow::bail!("git could not be started"),
                Some((_, _, Some(refusal))) => Ok(GitOutput {
                    success: false,
                    stdout: String::new(),
                    stderr: (*refusal).to_owned(),
                }),
            };
        }
        self.calls.lock().unwrap().push((
            cwd.into(),
            args.iter().map(|arg| (*arg).to_owned()).collect(),
        ));
        if let Some(output) = teardown_ref_output(args) {
            return Ok(output);
        }
        let scripted = self
            .rows
            .iter()
            .find(|(repository, command, _)| cwd.ends_with(repository) && args[0] == *command);
        let stdout = scripted.map_or(Some(""), |(_, _, stdout)| *stdout);
        Ok(GitOutput {
            success: stdout.is_some(),
            stdout: stdout.unwrap_or_default().to_owned(),
            stderr: String::new(),
        })
    }
}

#[test]
fn multi_repo_removal_identity_carries_the_branch_head_of_every_repository() {
    let session_id = SessionId::new();
    let io = MultiRepoIo { fail_repos: false };
    for (rows, expected) in [
        (
            vec![
                ("svc-a", "rev-parse", Some("aaa\n")),
                ("svc-b", "rev-parse", Some("bbb\n")),
            ],
            Some("aaa,bbb"),
        ),
        (
            vec![
                ("svc-a", "rev-parse", None),
                ("svc-b", "rev-parse", Some("bbb\n")),
            ],
            Some("bbb"),
        ),
        (
            vec![("svc-a", "rev-parse", None), ("svc-b", "rev-parse", None)],
            None,
        ),
    ] {
        let git = TableGit::new(rows);
        assert_eq!(
            resolve_removal_branch_head(&git, &io, Path::new("/repo"), session_id, "one"),
            Ok((session_id, expected.map(str::to_owned)))
        );
        let calls = git.calls.lock().unwrap();
        let asked = calls.iter().map(|(repo, _)| repo.as_path());
        assert_eq!(
            asked.collect::<Vec<_>>(),
            [Path::new("/repo/svc-a"), Path::new("/repo/svc-b")]
        );
    }
    assert_eq!(
        resolve_removal_branch_head(
            &TableGit::new(Vec::new()),
            &MultiRepoIo { fail_repos: true },
            Path::new("/repo"),
            session_id,
            "one",
        ),
        Err(SessionRuntimeError::Storage)
    );
}

/// The enumeration only sees a `.git` entry. When Git does not accept that
/// entry as a repository nothing of the session lives there, and a command run
/// in it would fail or act on a repository outside the workspace. Every
/// teardown step, the orphan inspection and the status read leave it alone.
#[test]
fn a_nested_directory_git_resolves_elsewhere_is_skipped_by_teardown_and_inspection() {
    let session_id = SessionId::new();
    let io = MultiRepoIo { fail_repos: false };
    let mut teardown = confined_teardown();
    teardown.delete_branch = true;
    teardown.branch_scope = SessionBranchScope::IncludeTemporary;
    let orphan: Vec<GitRow> = vec![
        ("svc-a", "symbolic-ref", Some("usagi/orphan\n")),
        ("svc-b", "symbolic-ref", Some("usagi/orphan\n")),
        ("svc-a", "rev-list", Some("0\n")),
        ("svc-b", "rev-list", Some("0\n")),
    ];
    let inspect = |rows: &[GitRow]| {
        inspect_orphan_with(
            &TableGit::new(rows.to_vec()),
            &io,
            Path::new("/repo"),
            "orphan",
        )
    };
    assert!(inspect(&orphan).safe_to_remove());

    for probe in [
        "fatal: not a gitdir '.git'\n",
        "fatal: invalid gitfile format: .git\n",
    ] {
        let reason = format!(
            "Git does not accept its .git entry as a repository ({})",
            probe.trim()
        );
        let mut rows = vec![
            ("svc-a", "probe", Some(probe)),
            // What the enclosing repository would answer, if it were asked.
            ("svc-a", "rev-parse", Some("outer\n")),
            ("svc-b", "rev-parse", Some("bbb\n")),
        ];
        let git = TableGit::new(rows.clone());
        assert_eq!(
            resolve_removal_branch_head(&git, &io, Path::new("/repo"), session_id, "one"),
            Ok((session_id, Some("bbb".to_owned())))
        );
        remove_teardown_tree(&git, &io, &teardown).unwrap();
        delete_teardown_branch(&git, &io, &teardown).unwrap();
        let calls = git.calls.lock().unwrap();
        assert!(calls.iter().any(|(_, args)| args[0] == "branch"));
        assert!(
            calls
                .iter()
                .all(|(repo, _)| repo == Path::new("/repo/svc-b"))
        );
        drop(calls);

        // An inspection that cannot see every repository diagnoses nothing.
        rows.extend(orphan.iter().copied());
        let diagnosis = inspect(&rows);
        assert!(diagnosis.path_present && !diagnosis.linked_worktree);
        assert!(!diagnosis.safe_to_remove());

        let skipped =
            format!("session Git effects skip the nested repository /repo/svc-a: {reason}");
        assert_eq!(MULTI_REPO_REPORTS.take(), vec![skipped; 4]);

        // A status read leaves the directory alone as well, and says nothing:
        // it repeats on every poll.
        let git = TableGit::new(rows.clone());
        let plan = SessionStatusPlan {
            state: WorkspaceLifecycleState::new(WorkspaceId::new(), Utc::now()),
            repo_root: "/repo".into(),
            data_home: "/data".into(),
            io: Arc::new(MultiRepoIo { fail_repos: false }),
        };
        plan.observe(&git, &operation()).unwrap();
        assert_eq!(
            git.calls
                .lock()
                .unwrap()
                .iter()
                .map(|(repo, _)| repo.to_str().unwrap())
                .collect::<Vec<_>>(),
            ["/repo/svc-b"]
        );
        assert!(MULTI_REPO_REPORTS.with_borrow(Vec::is_empty));
    }

    // A probe that cannot be run fails the step rather than guessing either way.
    let unrunnable: Vec<GitRow> = vec![("svc-a", "probe", None)];
    let git = TableGit::new(unrunnable.clone());
    assert_eq!(
        resolve_removal_branch_head(&git, &io, Path::new("/repo"), session_id, "one"),
        Err(SessionRuntimeError::Storage)
    );
    assert!(remove_teardown_tree(&git, &io, &teardown).is_err());
    assert!(delete_teardown_branch(&git, &io, &teardown).is_err());
    assert!(git.calls.lock().unwrap().is_empty());
    assert!(!inspect(&[unrunnable, orphan].concat()).safe_to_remove());
    assert!(MULTI_REPO_REPORTS.with_borrow(Vec::is_empty));
}

#[test]
fn multi_repo_teardown_force_deletes_only_the_branches_a_merged_head_proves() {
    let mut teardown = confined_teardown();
    teardown.delete_branch = true;
    // The PR inventory proved only `svc-a`'s head; `svc-b` moved past its own.
    teardown.merged_head_oid = Some("aaa,ccc".to_owned());
    let git = TableGit::new(vec![
        ("svc-a", "rev-parse", Some("aaa\n")),
        ("svc-b", "rev-parse", Some("bbb\n")),
    ]);
    delete_teardown_branch(&git, &MultiRepoIo { fail_repos: false }, &teardown).unwrap();
    let calls = git.calls.lock().unwrap();
    let deletions = calls
        .iter()
        .filter(|(_, args)| args[0] == "branch")
        .map(|(repo, args)| (repo.to_str().unwrap(), args[1].as_str()))
        .collect::<Vec<_>>();
    assert_eq!(deletions, [("/repo/svc-a", "-D"), ("/repo/svc-b", "-d")]);
}

#[test]
fn orphan_inspection_of_a_multi_repo_session_aggregates_every_repository() {
    let tmp = tempfile::tempdir().unwrap();
    let workspace = tmp.path();
    let session = workspace.join(STATE_DIR).join(SESSIONS_DIR).join("orphan");
    for repository in ["svc-a", "svc-b"] {
        std::fs::create_dir_all(workspace.join(repository).join(".git")).unwrap();
    }
    let link = |repository: &str| {
        std::fs::create_dir_all(session.join(repository)).unwrap();
        write_linked_worktree_marker(&workspace.join(repository), &session.join(repository));
    };
    let inspect = |rows: Vec<GitRow>| {
        inspect_orphan_with(
            &TableGit::new(rows),
            &SystemSessionWorktreeIo::unreported(),
            workspace,
            "orphan",
        )
    };
    let clean = |repository: &'static str| -> Vec<GitRow> {
        vec![
            (repository, "symbolic-ref", Some("usagi/orphan\n")),
            (repository, "status", Some("")),
            (repository, "rev-parse", Some("base\n")),
            (repository, "rev-list", Some("0\n")),
        ]
    };

    // A session missing the worktree of one repository is not recoverable.
    link("svc-a");
    let partial = inspect([clean("svc-a"), clean("svc-b")].concat());
    assert!(partial.path_present && !partial.linked_worktree);
    assert!(!partial.safe_to_remove());

    link("svc-b");
    let recoverable = inspect([clean("svc-a"), clean("svc-b")].concat());
    assert_eq!(
        recoverable,
        OrphanDiagnosis {
            branch: Some("usagi/orphan".to_owned()),
            dirty: Some(false),
            unmerged_commits: Some(0),
            path_present: true,
            linked_worktree: true,
        }
    );
    assert!(recoverable.safe_to_remove());

    // Disagreeing branches name nothing; dirtiness and unmerged work add up.
    let diverged = inspect(vec![
        ("svc-a", "symbolic-ref", Some("usagi/orphan\n")),
        ("svc-a", "status", Some("")),
        ("svc-a", "rev-parse", Some("base\n")),
        ("svc-a", "rev-list", Some("2\n")),
        ("svc-b", "symbolic-ref", Some("usagi/other\n")),
        ("svc-b", "status", Some(" M file\n")),
        ("svc-b", "rev-parse", Some("base\n")),
        ("svc-b", "rev-list", Some("3\n")),
    ]);
    assert_eq!(
        (diverged.branch, diverged.dirty, diverged.unmerged_commits),
        (None, Some(true), Some(5))
    );

    // One undiagnosable repository leaves the whole answer unknown.
    let unknown = inspect(
        [
            clean("svc-a"),
            vec![
                ("svc-b", "symbolic-ref", None),
                ("svc-b", "status", None),
                ("svc-b", "rev-parse", None),
            ],
        ]
        .concat(),
    );
    assert!(!unknown.safe_to_remove());
    assert_eq!(
        (unknown.branch, unknown.dirty, unknown.unmerged_commits),
        (None, None, None)
    );
}

#[test]
fn temporary_branch_inventory_errors_stop_teardown() {
    for (result, diagnosis) in [
        (ScriptedGitResult::Error, "injected Git IO failure"),
        (
            ScriptedGitResult::Output {
                success: false,
                stdout: "",
                stderr: "locked",
            },
            "inventory failed: locked",
        ),
        (
            ScriptedGitResult::Output {
                success: true,
                stdout: "refs/heads/main",
                stderr: "",
            },
            "exact session temporary branch",
        ),
        (
            ScriptedGitResult::Output {
                success: true,
                stdout: "refs/heads/usagi-tmp/one/�",
                stderr: "",
            },
            "exact session temporary branch",
        ),
    ] {
        let git = ScriptedGit::new(vec![result]);
        assert!(
            delete_temporary_branches(&git, Path::new("/repo"), "one", true)
                .unwrap_err()
                .contains(diagnosis)
        );
    }
}

#[test]
fn temporary_branch_inventory_deletes_each_exact_ref_and_propagates_git_refusals() {
    let repo = Path::new("/repo");
    let listed = || ScriptedGitResult::Output {
        success: true,
        stdout: "refs/heads/usagi-tmp/one/a\nrefs/heads/usagi-tmp/one/b\n",
        stderr: "",
    };
    let success = || ScriptedGitResult::Output {
        success: true,
        stdout: "",
        stderr: "",
    };
    // Each ordinary deletion checks ancestry before running branch -d.
    let ok = ScriptedGit::new([listed(), success(), success(), success(), success()]);
    delete_temporary_branches(&ok, repo, "one", false).unwrap();
    assert!(ok.results.lock().unwrap().is_empty());

    let busy = ScriptedGitResult::Output {
        success: false,
        stdout: "",
        stderr: "branch is checked out",
    };
    let git = ScriptedGit::new([listed(), success(), busy]);
    let error = delete_temporary_branches(&git, repo, "one", true).unwrap_err();
    assert!(error.contains("branch is checked out"));

    let gone = ScriptedGit::new([ScriptedGitResult::Output {
        success: false,
        stdout: "",
        stderr: "fatal: not a git repository",
    }]);
    delete_temporary_branches(&gone, repo, "one", false).unwrap();
}

#[test]
fn create_on_existing_failed_or_inflight_session_returns_error_instead_of_ok() {
    let (_tmp, mut runtime) = runtime(FakeSessionGit::ok());
    runtime
        .handle(SessionAction::Create, &operation(), &json!({"name":"one"}))
        .unwrap();

    // Failed with concrete failure summary -> DurableFailure(summary).
    let mut state = runtime.state().unwrap();
    let revision = state.state_revision;
    state.sessions[0].lifecycle = SessionLifecycle::Failed;
    state.sessions[0].failure = Some(Failure {
        stage: FailureStage::Create,
        summary: "worktree creation failed".into(),
    });
    runtime.store.replace_if_revision(revision, &state).unwrap();
    assert_eq!(
        runtime
            .handle(SessionAction::Create, &operation(), &json!({"name":"one"}))
            .unwrap_err(),
        SessionRuntimeError::DurableFailure("worktree creation failed".into())
    );

    // Failed without stored failure detail -> fallback DurableFailure message.
    let mut state = runtime.state().unwrap();
    let revision = state.state_revision;
    state.sessions[0].failure = None;
    runtime.store.replace_if_revision(revision, &state).unwrap();
    assert!(matches!(
        runtime.handle(SessionAction::Create, &operation(), &json!({"name":"one"})),
        Err(SessionRuntimeError::DurableFailure(message)) if message.contains("failed state")
    ));

    // In-flight lifecycles -> ScopeUnavailable.
    for lifecycle in [
        SessionLifecycle::Creating,
        SessionLifecycle::Initializing,
        SessionLifecycle::Deleting,
    ] {
        let mut state = runtime.state().unwrap();
        let revision = state.state_revision;
        state.sessions[0].lifecycle = lifecycle;
        runtime.store.replace_if_revision(revision, &state).unwrap();
        assert_eq!(
            runtime
                .handle(SessionAction::Create, &operation(), &json!({"name":"one"}))
                .unwrap_err(),
            SessionRuntimeError::ScopeUnavailable
        );
    }
}

#[test]
fn replay_prepared_create_validates_prefix_suffix_lifecycle_and_case() {
    let (_tmp, mut runtime) = runtime(FakeSessionGit::ok());
    for name in ["alpha", "FixPR42", "deleting", "failed"] {
        runtime
            .handle(SessionAction::Create, &operation(), &json!({"name": name}))
            .unwrap();
    }
    let (live_op, mixed_op, deleting_op, failed_op, removed_op, non_create_op) = (
        OperationId::new(),
        OperationId::new(),
        OperationId::new(),
        OperationId::new(),
        OperationId::new(),
        OperationId::new(),
    );
    let mut state = runtime.state().unwrap();
    let revision = state.state_revision;
    state
        .sessions
        .iter_mut()
        .find(|session| session.name == "deleting")
        .unwrap()
        .lifecycle = SessionLifecycle::Deleting;
    state
        .sessions
        .iter_mut()
        .find(|session| session.name == "failed")
        .unwrap()
        .lifecycle = SessionLifecycle::Failed;
    for (op_id, key) in [
        (live_op, "create:alpha:github=pr:42"),
        (mixed_op, "create:fixpr42:github=pr:77"),
        (deleting_op, "create:deleting:github=pr:91"),
        (failed_op, "create:failed:github=pr:92"),
        (removed_op, "create:gone:github=pr:99"),
        (non_create_op, "remove:alpha:github=pr:42"),
    ] {
        state.operations.push(OperationJournal {
            operation_id: op_id,
            owner_daemon_generation: DaemonGeneration::new(),
            status: OperationStatus::Succeeded,
            execution_attempt: 1,
            progress_revision: revision,
            semantic_key: key.to_owned(),
        });
    }
    runtime.store.replace_if_revision(revision, &state).unwrap();

    let scope = |key: &'static str, explicit: Option<&'static str>| PreparedCreateReplayScope {
        expected_source_key: key,
        explicit_name: explicit,
        parent_session_id: None,
        creator_agent_id: None,
    };

    assert_eq!(
        runtime
            .replay_prepared_create(CreateOrigin::Direct, live_op, scope("pr:42", None))
            .unwrap()
            .unwrap()
            .1
            .as_deref(),
        Some("alpha")
    );
    assert_eq!(
        runtime
            .replay_prepared_create(
                CreateOrigin::Direct,
                mixed_op,
                scope("pr:77", Some("FixPR42")),
            )
            .unwrap()
            .unwrap()
            .1
            .as_deref(),
        Some("FixPR42")
    );
    for (op_id, key) in [
        (removed_op, "pr:99"),
        (deleting_op, "pr:91"),
        (failed_op, "pr:92"),
    ] {
        assert_eq!(
            runtime
                .replay_prepared_create(CreateOrigin::Direct, op_id, scope(key, None))
                .unwrap()
                .unwrap()
                .1,
            None
        );
    }
    assert_eq!(
        runtime
            .replay_prepared_create(CreateOrigin::Direct, live_op, scope("pr:99", None))
            .unwrap_err(),
        SessionRuntimeError::IdempotencyConflict
    );
    assert_eq!(
        runtime
            .replay_prepared_create(CreateOrigin::Direct, non_create_op, scope("pr:42", None))
            .unwrap_err(),
        SessionRuntimeError::IdempotencyConflict
    );
}

#[test]
fn replay_prepared_create_enforces_mcp_caller_ownership() {
    let (_tmp, mut runtime) = runtime(FakeSessionGit::ok());
    let agent_a = AgentId::new();
    let agent_b = AgentId::new();
    let parent_a = SessionId::new();
    let parent_b = SessionId::new();
    runtime
        .handle(
            SessionAction::Create,
            &operation(),
            &json!({
                "name": "owned",
                "parent_session_id": parent_a,
                "creator_agent_id": agent_a,
            }),
        )
        .unwrap();
    let owned_op = OperationId::new();
    let mut state = runtime.state().unwrap();
    let revision = state.state_revision;
    state.operations.push(OperationJournal {
        operation_id: owned_op,
        owner_daemon_generation: DaemonGeneration::new(),
        status: OperationStatus::Succeeded,
        execution_attempt: 1,
        progress_revision: revision,
        semantic_key: "create:owned:github=pr:88".to_owned(),
    });
    runtime.store.replace_if_revision(revision, &state).unwrap();

    assert_eq!(
        runtime
            .replay_prepared_create(
                CreateOrigin::Direct,
                owned_op,
                PreparedCreateReplayScope {
                    expected_source_key: "pr:88",
                    explicit_name: None,
                    parent_session_id: Some(parent_a),
                    creator_agent_id: Some(agent_a),
                },
            )
            .unwrap()
            .unwrap()
            .1
            .as_deref(),
        Some("owned")
    );
    for (parent, agent) in [(Some(parent_a), agent_b), (Some(parent_b), agent_a)] {
        assert_eq!(
            runtime
                .replay_prepared_create(
                    CreateOrigin::Direct,
                    owned_op,
                    PreparedCreateReplayScope {
                        expected_source_key: "pr:88",
                        explicit_name: None,
                        parent_session_id: parent,
                        creator_agent_id: Some(agent),
                    },
                )
                .unwrap()
                .unwrap()
                .1,
            None
        );
    }
}

#[test]
fn set_keep_alive_persists_excludes_from_sleepable_and_rejects_unavailable_sessions() {
    let (_tmp, mut runtime) = runtime(FakeSessionGit::ok());
    runtime
        .handle(SessionAction::Create, &operation(), &json!({"name": "one"}))
        .unwrap();
    runtime
        .handle(SessionAction::Create, &operation(), &json!({"name": "two"}))
        .unwrap();

    let state = runtime.state().unwrap();
    let one_id = state
        .sessions
        .iter()
        .find(|s| s.name == "one")
        .unwrap()
        .session_id;
    let two_id = state
        .sessions
        .iter()
        .find(|s| s.name == "two")
        .unwrap()
        .session_id;
    assert!(runtime.kept_alive_sessions().unwrap().is_empty());
    assert_eq!(runtime.sleepable_sessions().unwrap().len(), 2);

    // Enable keep-alive on "one" and verify projection + sleepable exclusion.
    let rev_on = runtime.set_keep_alive(one_id, true).unwrap();
    assert!(rev_on > state.state_revision);
    assert_eq!(
        runtime.kept_alive_sessions().unwrap(),
        std::collections::BTreeSet::from([one_id])
    );
    assert_eq!(
        runtime.sleepable_sessions().unwrap(),
        vec![(two_id, "two".to_owned())]
    );
    let listed = runtime
        .handle(SessionAction::List, &operation(), &json!({}))
        .unwrap();
    let sessions = listed.body["sessions"].as_array().unwrap();
    assert!(
        sessions
            .iter()
            .any(|row| row["name"] == "one" && row["keep_alive"] == true)
    );

    // Disable keep-alive restores "one" to sleepable_sessions.
    let _ = runtime.set_keep_alive(one_id, false).unwrap();
    assert!(runtime.kept_alive_sessions().unwrap().is_empty());
    assert_eq!(runtime.sleepable_sessions().unwrap().len(), 2);

    // Unknown session -> Rejected.
    assert_eq!(
        runtime.set_keep_alive(SessionId::new(), true).unwrap_err(),
        SessionRuntimeError::Rejected
    );

    // Non-available session rejects set_keep_alive and is excluded from kept_alive & sleepable.
    let mut state = runtime.state().unwrap();
    let rev = state.state_revision;
    state.sessions[0].lifecycle = SessionLifecycle::Failed;
    state.sessions[0].keep_alive = true;
    runtime.store.replace_if_revision(rev, &state).unwrap();
    assert_eq!(
        runtime.set_keep_alive(one_id, false).unwrap_err(),
        SessionRuntimeError::Rejected
    );
    assert!(runtime.kept_alive_sessions().unwrap().is_empty());
    assert_eq!(
        runtime.sleepable_sessions().unwrap(),
        vec![(two_id, "two".to_owned())]
    );
}

#[test]
fn delegated_prepare_create_and_existing_session_role_lookup_preserve_caller_ownership() {
    let (tmp, runtime) = runtime(FakeSessionGit::ok());
    std::fs::write(
        tmp.path().join(".usagi/roles.toml"),
        "version = 1\n[defaults]\nsession = \"worker\"\n[roles.worker]\nsummary = \"Implement\"\nscopes = [\"session\"]\ninstructions = \"work\"\n[roles.reviewer]\nsummary = \"Review\"\nscopes = [\"session\"]\ninstructions = \"review\"\n",
    )
    .unwrap();
    let runtime = std::sync::Mutex::new(runtime);
    let git = FakeSessionGit::ok();
    let creator_agent = AgentId::new();
    let other_agent = AgentId::new();
    let caller = CallerRef {
        session_id: None,
        agent_id: creator_agent,
    };
    let other_caller = CallerRef {
        session_id: None,
        agent_id: other_agent,
    };
    let op_id = operation();
    let scope = PreparedCreateReplayScope {
        expected_source_key: "issue:77",
        explicit_name: Some("delegated-77"),
        parent_session_id: None,
        creator_agent_id: Some(creator_agent),
    };
    let (reply, replayed, prepared) =
        perform_delegated_create_with_prepare(&runtime, &git, &op_id, scope, || {
            Ok((
                json!({
                    "name": "delegated-77",
                    "role": "reviewer",
                    "parent_session_id": null,
                    "creator_agent_id": creator_agent,
                    "github_source_key": "issue:77",
                }),
                "prepared-meta",
            ))
        })
        .unwrap();
    assert_eq!(reply.body["sessions"][0]["name"], "delegated-77");
    assert_eq!(replayed, None);
    assert_eq!(prepared, Some("prepared-meta"));

    // Idempotent replay skips prepare and returns the created session name.
    let (_replay_reply, replayed_name, replay_prepared) = perform_delegated_create_with_prepare(
        &runtime,
        &git,
        &op_id,
        scope,
        || -> Result<(Value, &'static str), SessionRuntimeError> {
            panic!("replay must not re-run prepare")
        },
    )
    .unwrap();
    assert_eq!(replayed_name.as_deref(), Some("delegated-77"));
    assert_eq!(replay_prepared, None);

    // Caller-owned role lookup returns the saved role only to its exact creator.
    let guard = runtime.lock().unwrap();
    let state = guard.state().unwrap();
    assert!(names_session_operation(
        &state.operations[0].semantic_key,
        &semantic_key(SessionAction::DelegateBrief, "delegated-77"),
    ));
    assert_eq!(
        guard
            .existing_session_role_for_caller("delegated-77", &caller)
            .unwrap(),
        Some(Some(RoleId::new("reviewer").unwrap()))
    );
    assert_eq!(
        guard
            .existing_session_role_for_caller("delegated-77", &other_caller)
            .unwrap(),
        None
    );
    // Same creator_agent_id with a different parent_session_id must NOT match
    // (kills deleting `session.parent_session_id == caller.session_id`).
    let wrong_parent = CallerRef {
        session_id: Some(SessionId::new()),
        agent_id: caller.agent_id,
    };
    assert_eq!(
        guard
            .existing_session_role_for_caller("delegated-77", &wrong_parent)
            .unwrap(),
        None
    );
    // Same parent_session_id with a different creator_agent_id must NOT match
    // (kills deleting `session.creator_agent_id == Some(caller.agent_id)`).
    let wrong_agent = CallerRef {
        session_id: caller.session_id,
        agent_id: AgentId::new(),
    };
    assert_eq!(
        guard
            .existing_session_role_for_caller("delegated-77", &wrong_agent)
            .unwrap(),
        None
    );
    assert_eq!(
        guard
            .existing_session_role_for_caller("missing-session", &caller)
            .unwrap(),
        None
    );
}
