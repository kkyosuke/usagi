//! Root daemon Agent IPC regression with a fixture Codex executable.
//!
//! This deliberately starts the shipping composition root and talks only over
//! its Unix socket.  The fixture is placed on PATH, so neither a real Codex
//! installation nor credentials are needed.

#![cfg(unix)]

use std::ffi::OsStr;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use usagi_core::domain::agent::{
    AgentProfileId, AgentRuntimeInventoryState, AgentWorkspaceObservation,
};
use usagi_core::domain::id::{OperationId, SessionId, TerminalRef, WorkspaceId, WorktreeId};
use usagi_core::domain::session_lifecycle::AgentPhase;
use usagi_core::domain::settings::Settings;
use usagi_core::domain::terminal_launch::{
    TerminalLaunchRequest, TerminalLaunchScope, TerminalProfileId,
};
use usagi_core::infrastructure::client::{ClientPolicy, DaemonClient, IpcClient};
use usagi_core::infrastructure::ipc::ErrorCode;
use usagi_core::infrastructure::ipc::{
    AgentLaunchIntent, ClientError, DaemonReply, DaemonRequest, McpCallerContext, SessionAction,
    TerminalAction, TerminalGeometry, TerminalLaunchIntent, TerminalRequest,
};
use usagi_core::infrastructure::owner_routing::GenerationDirectory;
use usagi_core::infrastructure::store::workspace::Storage;
use usagi_daemon::infrastructure::generation_registry::{
    TrustedGenerationDirectory, read_registry_document,
};
use usagi_daemon::infrastructure::unix_transport::{
    connect_current, connect_generation, read_locator,
};

/// daemon の起動はすべて共有 fixture 経由にする（cwd の fixture 固定と exact reap）。
#[path = "support/daemon.rs"]
mod daemon_fixture;

use daemon_fixture::{Channel, usagi_command};

fn shipping_build_identity() -> usagi_core::infrastructure::ipc::BuildIdentity {
    usagi_core::infrastructure::ipc::build_identity(
        env!("CARGO_PKG_VERSION"),
        env!("USAGI_BUILD_COMMIT"),
        env!("USAGI_BUILD_TARGET"),
        env!("USAGI_BUILD_PROFILE"),
        env!("USAGI_BUILD_SOURCE_ID"),
    )
}

// The daemon is an instrumented child when cargo-llvm-cov runs this suite.
// Starting it can take longer than the normal test-runner budget on a loaded
// CI worker, even though it is healthy. Keep the readiness deadline above
// that startup variance; connection failures still fail deterministically.
const DAEMON_READINESS_TIMEOUT: Duration = Duration::from_secs(60);

// Repository preparation and the daemon must resolve the same Git executable.
// On macOS, the parent PATH can select Homebrew Git while the daemon selects
// Apple's developer-tool launcher. Preparation below also uses the daemon's HOME.
const FIXTURE_SYSTEM_PATH: &str = "/usr/bin:/bin";

/// Each case starts the shipping daemon binary. Serialising those startups
/// avoids starving a loaded worker and turning socket publication into a
/// spurious readiness timeout.
///
/// The lock is shared with every other heavy E2E in this checkout and is held
/// across processes, because an in-process mutex leaves the two cargo
/// invocations of the same tree (`cargo test` and `cargo llvm-cov`) free to run
/// their real daemons and real PTYs at the same time.
fn serial() -> daemon_fixture::HeavyE2eLock {
    daemon_fixture::heavy_e2e_lock()
}

fn short_dir(prefix: &str) -> tempfile::TempDir {
    daemon_fixture::short_dir(prefix)
}

fn channel_data_dir(home: &Path) -> PathBuf {
    Channel::Local.data_dir(home)
}

fn git(repo: &Path, args: &[&str]) {
    let status = Command::new("git")
        .env("PATH", FIXTURE_SYSTEM_PATH)
        .arg("-C")
        .arg(repo)
        .args(args)
        // Hooks export these for their own worktree. Fixture repositories
        // must not inherit them, or parallel coverage runs mutate the parent.
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_INDEX_FILE")
        .status()
        .expect("git must start for the temporary fixture repository");
    assert!(status.success(), "git {args:?} failed");
}

fn fixture_repo() -> tempfile::TempDir {
    let repo = short_dir("usagi-agent-repo-");
    init_fixture_repo(repo.path());
    repo
}

/// Turn an existing directory into a repository with one commit.
fn init_fixture_repo(repo: &Path) {
    git(repo, &["init", "-q"]);
    git(repo, &["config", "user.email", "agent-e2e@example.test"]);
    git(repo, &["config", "user.name", "Agent E2E"]);
    git(repo, &["config", "commit.gpgsign", "false"]);
    fs::write(repo.join("README.md"), "fixture\n").unwrap();
    git(repo, &["add", "README.md"]);
    git(repo, &["commit", "-qm", "fixture"]);
}

/// Install a fixture Codex CLI: the `login status` readiness contract, the
/// session capture, and a one-line conversation.
fn write_codex(bin: &Path, count: &Path, ready_status: i32) {
    fs::create_dir_all(bin).unwrap();
    let usagi = shell_quote(env!("CARGO_BIN_EXE_usagi"));
    let script = format!(
        "#!/bin/sh\nif [ \"$1\" = login ] && [ \"$2\" = status ]; then exit {ready_status}; fi\nif [ \"${{USAGI_PTY_SENTINEL+set}}\" = set ]; then exit 9; fi\nresuming=false\nfor argument in \"$@\"; do if [ \"$argument\" = resume ]; then resuming=true; fi; done\nif [ \"$resuming\" = false ]; then\n  printf '%s' '{{\"session_id\":\"fixture-codex-session\",\"transcript_path\":\"/must/not/be/read.jsonl\",\"cwd\":\"/fixture\",\"hook_event_name\":\"SessionStart\",\"model\":\"fixture\"}}' | {usagi} codex-session-capture || exit 8\nfi\nprintf '%s\\n' spawn >> \"{}\"\nprintf 'ready\\n'\nIFS= read line || exit 0\nprintf 'input:%s\\n' \"$line\"\n",
        count.display(),
    );
    let path = bin.join("codex");
    fs::write(&path, script).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
}

/// Fixture whose resumed conversation remains live without waiting for test
/// input. The original invocation still uses the ordinary one-line lifecycle;
/// only the daemon-restart replacement parks until fixture cleanup.
fn write_restartable_codex(bin: &Path, count: &Path) {
    write_restartable_codex_with_capture(bin, count, true);
}

fn write_restartable_codex_with_capture(bin: &Path, count: &Path, capture_start: bool) {
    fs::create_dir_all(bin).unwrap();
    let usagi = shell_quote(env!("CARGO_BIN_EXE_usagi"));
    let (event, hook) = if capture_start {
        ("SessionStart", "codex-session-capture")
    } else {
        ("PreToolUse", "agent-phase running")
    };
    let script = format!(
        "#!/bin/sh\nif [ \"$1\" = login ] && [ \"$2\" = status ]; then exit 0; fi\nif [ \"${{USAGI_PTY_SENTINEL+set}}\" = set ]; then exit 9; fi\nresuming=false\nfor argument in \"$@\"; do if [ \"$argument\" = resume ]; then resuming=true; fi; done\nif [ \"$resuming\" = false ]; then\n  printf '%s' '{{\"session_id\":\"fixture-codex-session\",\"transcript_path\":\"/must/not/be/read.jsonl\",\"cwd\":\"/fixture\",\"hook_event_name\":\"{event}\",\"model\":\"fixture\"}}' | {usagi} {hook} || exit 8\nfi\nprintf 'spawn:%s\\n' \"$*\" >> \"{}\"\nprintf 'ready\\n'\nif [ \"$resuming\" = true ]; then trap 'exit 0' TERM; while :; do sleep 1; done; fi\nIFS= read line || exit 0\nprintf 'input:%s\\n' \"$line\"\n",
        count.display(),
    );
    let path = bin.join("codex");
    fs::write(&path, script).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

/// Each workspace captures a distinct native conversation and records both its
/// actual launch directory and resume arguments, so cross-workspace swaps fail.
fn write_workspace_codex(bin: &Path, count: &Path, first: &Path, second: &Path) {
    fs::create_dir_all(bin).unwrap();
    let script = format!(
        r#"#!/bin/sh
if [ "$1" = login ] && [ "$2" = status ]; then exit 0; fi
case "$PWD/" in
    {first}/*) session=fixture-first ;;
    {second}/*) session=fixture-second ;;
    *) exit 10 ;;
esac
resuming=false
for argument in "$@"; do if [ "$argument" = resume ]; then resuming=true; fi; done
if [ "$resuming" = false ]; then
    printf '{{"session_id":"%s","hook_event_name":"SessionStart"}}' "$session" | {usagi} codex-session-capture || exit 8
fi
printf '{{"session_id":"%s","hook_event_name":"PreToolUse"}}' "$session" | {usagi} agent-phase running || exit 9
printf '%s:%s\n' "$session" "$*" >> {count}
printf 'ready\n'
trap 'exit 0' TERM
while :; do sleep 1; done
"#,
        first = shell_quote(fs::canonicalize(first).unwrap().to_str().unwrap()),
        second = shell_quote(fs::canonicalize(second).unwrap().to_str().unwrap()),
        usagi = shell_quote(env!("CARGO_BIN_EXE_usagi")),
        count = shell_quote(count.to_str().unwrap()),
    );
    let path = bin.join("codex");
    fs::write(&path, script).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

/// Antigravity fixture which loads the daemon-private workspace configuration, runs
/// its structured starting hook, and records exact argv for cold-restart resume.
fn write_restartable_agy(bin: &Path, count: &Path, argv: &Path) {
    fs::create_dir_all(bin).unwrap();
    let usagi = shell_quote(env!("CARGO_BIN_EXE_usagi"));
    let script = format!(
        r#"#!/bin/sh
if [ "$1" = models ]; then exit 0; fi
if [ "${{USAGI_PTY_SENTINEL+set}}" = set ]; then exit 9; fi
plugin_workspace=
conversation_id=
headless=false
previous=
for argument in "$@"; do
  if [ "$previous" = --add-dir ]; then plugin_workspace="$argument"; fi
  if [ "$previous" = --conversation ]; then conversation_id="$argument"; fi
  if [ "$previous" = --print ]; then headless=true; fi
  previous="$argument"
done
[ -n "$plugin_workspace" ] || exit 10
configuration="$plugin_workspace/.agents"
[ -f "$configuration/mcp_config.json" ] || exit 12
[ -f "$configuration/hooks.json" ] || exit 13
grep -q '"PreInvocation"' "$configuration/hooks.json" || exit 14
resuming=true
if [ -z "$conversation_id" ]; then conversation_id=fixture-agy-conversation; resuming=false; fi
response=$(printf '%s' '{{"conversationId":"'"$conversation_id"'","workspacePaths":["/fixture"]}}' | {usagi} agent-phase running --hook-event PreInvocation) || exit 15
[ "$response" = '{{}}' ] || exit 16
{usagi} agy-system-prompt > {context} || exit 17
printf '%s\0' "$@" > {argv}
printf 'spawn\n' >> {count}
printf 'agy-ready\n'
if [ "$headless" = true ]; then exit 0; fi
if [ "$resuming" = true ]; then trap 'exit 0' TERM; while :; do sleep 1; done; fi
IFS= read line || exit 0
printf 'input:%s\n' "$line"
"#,
        context = shell_quote(argv.with_extension("context").to_str().unwrap()),
        argv = shell_quote(argv.to_str().unwrap()),
        count = shell_quote(count.to_str().unwrap()),
    );
    let path = bin.join("agy");
    fs::write(&path, script).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn nul_arguments(path: &Path) -> Vec<String> {
    fs::read(path)
        .unwrap()
        .split(|byte| *byte == 0)
        .filter(|argument| !argument.is_empty())
        .map(|argument| String::from_utf8(argument.to_vec()).unwrap())
        .collect()
}

/// Restartable provider whose successor readiness can be held until the test
/// has killed the lifecycle requester. The daemon recovery worker, rather than
/// that requester, must still consume the durable restart transaction.
fn write_recovery_gated_codex(
    bin: &Path,
    count: &Path,
    block: &Path,
    probed: &Path,
    release: &Path,
) {
    fs::create_dir_all(bin).unwrap();
    let usagi = shell_quote(env!("CARGO_BIN_EXE_usagi"));
    let script = format!(
        "#!/bin/sh\nif [ \"$1\" = login ] && [ \"$2\" = status ]; then\n  if [ -f '{}' ]; then : > '{}'; while [ ! -f '{}' ]; do sleep 0.05; done; fi\n  exit 0\nfi\nif [ \"${{USAGI_PTY_SENTINEL+set}}\" = set ]; then exit 9; fi\nresuming=false\nfor argument in \"$@\"; do if [ \"$argument\" = resume ]; then resuming=true; fi; done\nif [ \"$resuming\" = false ]; then\n  printf '%s' '{{\"session_id\":\"fixture-codex-session\",\"transcript_path\":\"/must/not/be/read.jsonl\",\"cwd\":\"/fixture\",\"hook_event_name\":\"SessionStart\",\"model\":\"fixture\"}}' | {usagi} codex-session-capture || exit 8\nfi\nprintf 'spawn:%s\\n' \"$*\" >> \"{}\"\nprintf 'ready\\n'\nif [ \"$resuming\" = true ]; then trap 'exit 0' TERM; while :; do sleep 1; done; fi\nIFS= read line || exit 0\nprintf 'input:%s\\n' \"$line\"\n",
        block.display(),
        probed.display(),
        release.display(),
        count.display(),
    );
    let path = bin.join("codex");
    fs::write(&path, script).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

/// Quote one UTF-8 path as a single POSIX shell word. Cargo may place the test
/// binary under a target directory containing spaces, quotes, or a literal
/// `$HOME`; double quotes would re-expand that text inside the fixture provider.
fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', r#"'"'"'"#))
}

fn write_switchable_hung_codex(bin: &Path, count: &Path, hang: &Path, probes: &Path) {
    fs::create_dir_all(bin).unwrap();
    let script = format!(
        "#!/bin/sh\nif [ \"$1\" = login ] && [ \"$2\" = status ]; then\n  if [ -f '{}' ]; then echo $$ >> '{}'; trap '' TERM; while :; do :; done; fi\n  exit 0\nfi\nprintf '%s\\n' spawn >> '{}'\nprintf 'ready\\n'\nIFS= read line || exit 0\nprintf 'input:%s\\n' \"$line\"\n",
        hang.display(),
        probes.display(),
        count.display(),
    );
    let path = bin.join("codex");
    fs::write(&path, script).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn fixture_shell_quote_preserves_metacharacters_as_one_word() {
    let _serial = serial();
    let value = "/tmp/$HOME/it's a target";
    let output = Command::new("/bin/sh")
        .args(["-c", &format!("printf '%s' {}", shell_quote(value))])
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(output.stdout, value.as_bytes());
}

fn write_shell(path: &Path, count: &Path) {
    let script = format!(
        "#!/bin/sh\nif [ \"${{USAGI_PTY_SENTINEL+set}}\" = set ]; then exit 9; fi\nprintf '%s\\n' spawn >> \"{}\"\nprintf 'shell-ready\\n'\nIFS= read line || exit 0\nprintf 'shell-input:%s\\n' \"$line\"\nexit 0\n",
        count.display()
    );
    fs::write(path, script).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn write_two_input_shell(path: &Path) {
    let script = "#!/bin/sh\nprintf 'shell-ready\\n'\nIFS= read first || exit 1\nprintf 'shell-input:%s\\n' \"$first\"\nIFS= read second || exit 1\nprintf 'shell-input:%s\\n' \"$second\"\n";
    fs::write(path, script).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

struct Daemon {
    child: Child,
}

impl Drop for Daemon {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Daemon {
    fn terminate_and_wait(&mut self, timeout: Duration) -> bool {
        // SAFETY: this fixture owns the exact child represented by `Child` and
        // sends the daemon's documented graceful shutdown signal to that pid.
        assert_eq!(
            unsafe { libc::kill(self.child.id().cast_signed(), libc::SIGTERM) },
            0
        );
        let deadline = Instant::now() + timeout;
        loop {
            if self.child.try_wait().is_ok_and(|status| status.is_some()) {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            thread::yield_now();
        }
    }
}

fn start_daemon(repo: &Path, home: &Path, path: &Path, shell: Option<&Path>) -> Daemon {
    let data_dir = channel_data_dir(home);
    fs::create_dir(&data_dir).expect("daemon data directory exists before serve");
    fs::set_permissions(&data_dir, fs::Permissions::from_mode(0o700)).unwrap();
    spawn_daemon(repo, home, path, shell)
}

fn start_daemon_with_sandbox_home(repo: &Path, home: &Path, path: &Path) -> Daemon {
    let data_dir = channel_data_dir(home);
    fs::create_dir(&data_dir).expect("daemon data directory exists before serve");
    fs::set_permissions(&data_dir, fs::Permissions::from_mode(0o700)).unwrap();
    spawn_daemon_command(repo, home, path, None, None, Some(home))
}

fn start_daemon_with_source_identity(
    repo: &Path,
    home: &Path,
    path: &Path,
    shell: &Path,
    source_identity: &str,
) -> Daemon {
    let data_dir = channel_data_dir(home);
    fs::create_dir(&data_dir).expect("daemon data directory exists before serve");
    fs::set_permissions(&data_dir, fs::Permissions::from_mode(0o700)).unwrap();
    spawn_daemon_command(repo, home, path, Some(shell), Some(source_identity), None)
}

/// Start a daemon against an existing home, as a cold restart does. The data
/// directory is already published, so it is not re-created here.
fn spawn_daemon(repo: &Path, home: &Path, path: &Path, shell: Option<&Path>) -> Daemon {
    spawn_daemon_command(repo, home, path, shell, None, None)
}

fn spawn_daemon_command(
    repo: &Path,
    home: &Path,
    path: &Path,
    shell: Option<&Path>,
    source_identity: Option<&str>,
    sandbox_home: Option<&Path>,
) -> Daemon {
    let fixture_path = format!("{}:{FIXTURE_SYSTEM_PATH}", path.display());
    let mut command = usagi_command(
        home,
        Channel::Local,
        repo,
        &["daemon".as_ref(), "serve".as_ref()],
    );
    if let Some(home) = sandbox_home {
        prepare_sandbox_git(repo, home, &fixture_path);
    }
    command
        .env("PATH", fixture_path)
        .env("USAGI_PTY_SENTINEL", "must-not-leak")
        // Claude は OS sandbox launcher 経由で起動するため、backend を持たない CI でも live
        // 配線を通すテスト専用 seam を有効にする（debug ビルド限定）。
        .env(
            usagi_core::usecase::claude_sandbox::PASSTHROUGH_ENVIRONMENT_VARIABLE,
            "1",
        );
    if let Some(sandbox_home) = sandbox_home {
        command.env("HOME", sandbox_home);
    }
    if let Some(shell) = shell {
        command.env("SHELL", shell);
    }
    if let Some(source_identity) = source_identity {
        command.env("USAGI_TEST_BUILD_SOURCE_ID", source_identity);
    }
    let child = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("root daemon starts");
    Daemon { child }
}

/// Keep external toolchain initialization outside the product's bounded Git
/// observations. Sandbox cases use a committed `fixture_repo`, but a new HOME
/// needs its own preparation with the daemon's cwd, PATH, and Git confinement.
fn prepare_sandbox_git(repo: &Path, home: &Path, path: &str) {
    use usagi_core::infrastructure::bounded_process::{ChildPolicy, execute_command_output};
    use usagi_core::infrastructure::git::confined_git_command;

    let mut command = confined_git_command(repo);
    command
        .args(["rev-parse", "--verify", "--end-of-options", "HEAD^{commit}"])
        .current_dir(repo)
        .env("PATH", path)
        .env("HOME", home);
    let output = execute_command_output(
        command,
        ChildPolicy {
            timeout: Duration::from_secs(30),
            terminate_grace: Duration::from_millis(100),
            output_limit: 64 * 1024,
        },
    )
    .expect("the fixture Git toolchain is ready in the daemon environment");
    assert!(
        output.success,
        "fixture HEAD resolves before the daemon starts: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// This test process's client incarnation, shared by every connection it opens.
fn client_incarnation() -> &'static str {
    static INCARNATION: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    INCARNATION.get_or_init(|| usagi_core::domain::id::ClientId::new().as_str())
}

/// Everything the daemon recorded in this data directory, or a note that it
/// recorded nothing.
///
/// The daemon installs a process-wide panic hook that writes every thread's
/// panic here before it unwinds ([5. daemon](../document/05-daemon.md)), and its
/// stderr goes to `/dev/null` exactly as in production. This log is therefore the
/// only place a failing run can tell "the daemon refused/closed for a bounded,
/// expected reason" apart from "a daemon worker panicked".
fn daemon_error_log(data_dir: &Path) -> String {
    let logs = data_dir.join("logs");
    let Ok(entries) = fs::read_dir(&logs) else {
        return format!("daemon error log: none ({})", logs.display());
    };
    let mut recorded = Vec::new();
    for entry in entries.flatten() {
        if let Ok(text) = fs::read_to_string(entry.path())
            && !text.trim().is_empty()
        {
            recorded.push(format!("--- {}\n{text}", entry.path().display()));
        }
    }
    if recorded.is_empty() {
        return "daemon error log: empty".to_owned();
    }
    format!("daemon error log:\n{}", recorded.join("\n"))
}

/// Fails the moment a daemon thread panicked, instead of letting a bounded
/// retry spend its deadline on a process that has already lost a worker.
///
/// Every retry below is allowed to absorb a *transient* refusal; none of them
/// may absorb a panic, which is the product failure this suite exists to catch.
fn assert_no_daemon_panic(data_dir: &Path, context: &str) {
    let recorded = daemon_error_log(data_dir);
    assert!(
        !recorded.contains("daemon panicked"),
        "a daemon thread panicked while {context}\n{recorded}"
    );
}

fn client(data_dir: &Path) -> IpcClient<std::os::unix::net::UnixStream> {
    client_ready(
        data_dir,
        DAEMON_READINESS_TIMEOUT,
        None,
        "publish its socket",
    )
}

/// The readiness wait behind [`client`], with the bound and the liveness
/// expectation the caller actually has.
///
/// `live` is the daemon this connection must reach. Passing it keeps a caller's
/// own fast-fail reachable: without it, a successor that dies during the
/// handshake is absorbed by this retry for the whole readiness window, and the
/// caller's "the successor exited" assertion never runs. `what` names the thing
/// being waited for, so a bound that expires reports the caller's question
/// rather than a generic socket wait.
fn client_ready(
    data_dir: &Path,
    timeout: Duration,
    live: Option<u64>,
    what: &str,
) -> IpcClient<std::os::unix::net::UnixStream> {
    let deadline = Instant::now() + timeout;
    let daemon_dir = data_dir.join("daemon");
    let mut last_transport_failure = None;
    loop {
        // `connect_current` creates a missing endpoint directory for general
        // callers. This fixture starts the daemon concurrently, so wait for
        // the owner to create and privatise it instead of racing that setup.
        if daemon_dir.exists()
            && let Ok(stream) = connect_current(data_dir)
        {
            let auth = usagi_daemon::infrastructure::unix_transport::read_current_client_auth_token(
                data_dir,
            );
            match IpcClient::connect_with_auth(
                stream,
                // A canonical, process-stable client incarnation, exactly as the
                // composition root declares. The daemon keys durable per-client
                // state (the terminal input operation ledger) on it, so every
                // connection this fixture opens must present the same value.
                client_incarnation().to_owned(),
                OperationId::new().to_string(),
                ClientPolicy::cli(),
                shipping_build_identity(),
                daemon_fixture::client_workspace(data_dir),
                auth.as_deref(),
            ) {
                Ok(client) => return client,
                // A socket that closes without a framed answer is a *transport*
                // failure, not a refusal: the daemon can still be publishing its
                // endpoint, retiring a listener a locator read a moment earlier
                // still named, or failing an accepted connection closed under its
                // pre-handshake bounds. Production treats exactly these as
                // retryable on a fresh connection, because nothing was dispatched
                // (`PolicyClient` in `usagi_core::infrastructure::client`), so this
                // readiness wait does too rather than turning one lost connection
                // into a suite failure. A *framed* refusal is definitive and is
                // surfaced immediately below.
                Err(error) if error.is_transport_failure() => {
                    assert_no_daemon_panic(data_dir, "a client was completing its handshake");
                    last_transport_failure = Some(error);
                }
                Err(error) => panic!("Unix IPC handshake is refused: {error:?}"),
            }
        }
        if let Some(pid) = live {
            assert!(
                alive(pid),
                "the daemon that had to {what} exited during the handshake; \
                 last transport failure: {last_transport_failure:?}\n{}",
                daemon_error_log(data_dir)
            );
        }
        assert!(
            Instant::now() < deadline,
            "the daemon did not {what} within {}s; \
             last transport failure: {last_transport_failure:?}\n{}",
            timeout.as_secs(),
            daemon_error_log(data_dir)
        );
        thread::sleep(Duration::from_millis(20));
    }
}

fn raw_connection(data_dir: &Path) -> UnixStream {
    connect_current(data_dir).expect("published daemon socket accepts a raw peer")
}

fn connection_closed(stream: &mut UnixStream) -> bool {
    stream.set_nonblocking(true).unwrap();
    let mut byte = [0_u8; 1];
    match stream.read(&mut byte) {
        Ok(0) => true,
        Ok(_) => false,
        Err(error)
            if matches!(
                error.kind(),
                std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
            ) =>
        {
            false
        }
        Err(_) => true,
    }
}

fn observe_until(timeout: Duration, mut observation: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if observation() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::yield_now();
    }
}

fn available_scope(client: &mut impl DaemonClient) -> (WorkspaceId, SessionId, WorktreeId) {
    let reply = client
        .request(DaemonRequest::Session {
            action: SessionAction::Create,
            operation_id: OperationId::new().to_string(),
            payload: serde_json::json!({"name": "agent-e2e"}),
        })
        .expect("session fixture is created through root IPC");
    let body = match reply {
        DaemonReply::Accepted { body, .. } | DaemonReply::Ok(body) => body,
    };
    let workspace = serde_json::from_value(body["workspace_id"].clone()).unwrap();
    let sessions = body["sessions"].as_array().expect("session snapshot array");
    let session = sessions
        .iter()
        .find(|session| session["name"] == "agent-e2e")
        .expect("created session is present");
    (
        workspace,
        serde_json::from_value(session["session_id"].clone()).unwrap(),
        serde_json::from_value(session["worktree_id"].clone()).unwrap(),
    )
}

/// A fresh sandbox HOME can require toolchain initialization before Git's
/// ordinary two-second observations. Prepare the exact daemon environment;
/// preparing only the parent HOME must not make this case pass.
#[test]
fn sandbox_home_prepares_git_before_bounded_session_creation() {
    let _serial = serial();
    let repo = fixture_repo();
    let home = short_dir("usagi-git-home-");
    let bin = home.path().join("bin");
    fs::create_dir(&bin).unwrap();
    let ready = home.path().join("git-ready");
    let resolutions = home.path().join("git-resolutions");
    let fixture_path = format!("{}:{FIXTURE_SYSTEM_PATH}", bin.display());
    let script = format!(
        r#"#!/bin/sh
set -eu
[ "$HOME" = {home} ]
[ "$PATH" = {fixture_path} ]
[ "$(pwd -P)" = {repo} ]
[ "$GIT_TERMINAL_PROMPT" = 0 ]
[ "$LC_ALL" = C ]
for argument in "$@"; do
  if [ "$argument" = 'HEAD^{{commit}}' ]; then
    if [ ! -f {ready} ]; then
      sleep 3
      printf 'ready\n' > {ready}
    fi
    printf 'resolved\n' >> {resolutions}
  fi
done
PATH={system_path}
export PATH
exec git "$@"
"#,
        home = shell_quote(home.path().to_str().unwrap()),
        fixture_path = shell_quote(&fixture_path),
        repo = shell_quote(repo.path().canonicalize().unwrap().to_str().unwrap()),
        ready = shell_quote(ready.to_str().unwrap()),
        resolutions = shell_quote(resolutions.to_str().unwrap()),
        system_path = shell_quote(FIXTURE_SYSTEM_PATH),
    );
    let shim = bin.join("git");
    fs::write(&shim, script).unwrap();
    fs::set_permissions(&shim, fs::Permissions::from_mode(0o755)).unwrap();

    let _daemon = start_daemon_with_sandbox_home(repo.path(), home.path(), &bin);
    let mut client = client(&channel_data_dir(home.path()));
    let _scope = available_scope(&mut client);
    assert!(ready.is_file(), "the exact HOME toolchain was prepared");
    assert!(
        fs::read_to_string(resolutions).unwrap().lines().count() >= 2,
        "both preparation and the real session create must resolve HEAD"
    );
}

/// The shipped daemon must give its real PTY children a service namespace
/// independent of the caller's GUI login, while preserving OS user lookup.
#[cfg(target_os = "macos")]
#[test]
fn macos_daemon_ptys_use_persistent_user_service_context() {
    let _serial = serial();
    let repo = fixture_repo();
    let home = short_dir("usagi-context-");
    let bin = home.path().join("bin");
    fs::create_dir(&bin).unwrap();
    let shell = bin.join("context-shell");
    let result = home.path().join("context-result");
    fs::write(
        &shell,
        format!(
            "#!/bin/sh\nset -eu\n{{\n/bin/launchctl managername\n/usr/bin/id -un\n/usr/bin/ssh -F /dev/null -G git@example.invalid >/dev/null\nprintf 'ready\\n'\n}} > {}\n",
            shell_quote(result.to_str().unwrap()),
        ),
    ).unwrap();
    fs::set_permissions(&shell, fs::Permissions::from_mode(0o755)).unwrap();
    let _daemon = start_daemon(repo.path(), home.path(), &bin, Some(&shell));
    let data_dir = channel_data_dir(home.path());
    let mut client = client(&data_dir);
    let (workspace, session, worktree) = available_scope(&mut client);
    client
        .request(DaemonRequest::Terminal {
            action: TerminalAction::Launch,
            payload: serde_json::to_value(TerminalRequest::Launch {
                intent: TerminalLaunchIntent {
                    request: TerminalLaunchRequest {
                        profile_id: TerminalProfileId::new("login-shell").unwrap(),
                        scope: TerminalLaunchScope {
                            workspace_id: workspace,
                            session_id: Some(session),
                            worktree_id: worktree,
                        },
                    },
                    geometry: TerminalGeometry { cols: 80, rows: 24 },
                    launch_operation: None,
                },
            })
            .unwrap(),
        })
        .expect("the generic PTY launches through the shipping daemon");
    let expected_user = usagi_daemon::infrastructure::os_user::effective_user_name()
        .expect("the fixture's effective UID has an OS user record");
    let expected = format!("Background\n{expected_user}\nready\n");
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let actual = fs::read_to_string(&result).unwrap_or_default();
        if actual == expected {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "PTY context probe: {actual:?}; {}",
            daemon_error_log(&data_dir)
        );
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
#[allow(clippy::too_many_lines)] // One daemon exercises both live owners and retained history before reclaiming the same cache.
fn session_cache_cleanup_reports_usage_and_keeps_the_session() {
    fn caches(client: &mut impl DaemonClient, apply: bool) -> serde_json::Value {
        let accepted = match client
            .request(DaemonRequest::Session {
                action: SessionAction::Cache,
                operation_id: OperationId::new().to_string(),
                payload: serde_json::json!({"apply":apply}),
            })
            .unwrap()
        {
            DaemonReply::Ok(body) | DaemonReply::Accepted { body, .. } => body,
        };
        assert!(matches!(
            accepted["state"].as_str(),
            Some("queued" | "running")
        ));
        let mut result = None;
        assert!(observe_until(Duration::from_secs(20), || {
            let status = match client
                .request(DaemonRequest::Session {
                    action: SessionAction::Cache,
                    operation_id: OperationId::new().to_string(),
                    payload: serde_json::json!({"status":true}),
                })
                .unwrap()
            {
                DaemonReply::Ok(body) | DaemonReply::Accepted { body, .. } => body,
            };
            assert_eq!(status["operation_id"], accepted["operation_id"]);
            assert_ne!(status["state"], "failed", "{status}");
            if status["state"] == "completed" {
                result = Some(status["result"].clone());
                true
            } else {
                false
            }
        }));
        result.unwrap()
    }
    fn finish_input(client: &mut impl DaemonClient, terminal: &TerminalRef) {
        let subscription = attach(client, terminal);
        client
            .request(DaemonRequest::Terminal {
                action: TerminalAction::Input,
                payload: serde_json::to_value(TerminalRequest::Input {
                    terminal: terminal.clone(),
                    subscription,
                    input_seq: 0,
                    input_operation: None,
                    bytes: b"go\n".to_vec(),
                })
                .unwrap(),
            })
            .unwrap();
    }
    let _serial = serial();
    let repo = fixture_repo();
    fs::write(repo.path().join(".gitignore"), "target/\n").unwrap();
    git(repo.path(), &["add", ".gitignore"]);
    git(repo.path(), &["commit", "-qm", "ignore generated target"]);
    fs::create_dir(repo.path().join(".usagi")).unwrap();
    let config = repo.path().join(".usagi/config.toml");
    fs::write(
        &config,
        "[session.cache_cleanup]\npaths = ['target']\nmax_bytes = 0\n",
    )
    .unwrap();
    let home = short_dir("usagi-cache-");
    let bin = home.path().join("bin");
    write_codex(&bin, &home.path().join("codex-count"), 0);
    let shell = bin.join("fixture-shell");
    write_shell(&shell, &home.path().join("shell-count"));
    let _daemon = start_daemon(repo.path(), home.path(), &bin, Some(&shell));
    let mut client = client(&channel_data_dir(home.path()));
    let (workspace, session, worktree) = available_scope(&mut client);
    let root = repo.path().join(".usagi/sessions/agent-e2e");
    let target = root.join("target");
    fs::create_dir(&target).unwrap();
    fs::write(target.join("artifact"), vec![1u8; 8192]).unwrap();
    let dry = caches(&mut client, false);
    assert_eq!(dry["enabled"], true);
    assert_eq!(dry["candidates"][0]["selected"], true);
    assert!(dry["candidates"][0]["bytes"].as_u64().unwrap() >= 8192);
    let (operation, agent_terminal) = launch(&mut client, workspace, session, None);
    assert_eq!(
        caches(&mut client, false)["candidates"][0]["protected"],
        true
    );
    assert_eq!(caches(&mut client, true)["removed"], 0);
    assert!(target.exists());
    finish_input(&mut client, &agent_terminal);
    wait_for_agent_completion(&mut client, &operation, workspace, session, None);
    let reply = client
        .request(DaemonRequest::Terminal {
            action: TerminalAction::Launch,
            payload: serde_json::to_value(TerminalRequest::Launch {
                intent: TerminalLaunchIntent {
                    request: TerminalLaunchRequest {
                        profile_id: TerminalProfileId::new("login-shell").unwrap(),
                        scope: TerminalLaunchScope {
                            workspace_id: workspace,
                            session_id: Some(session),
                            worktree_id: worktree,
                        },
                    },
                    geometry: TerminalGeometry { cols: 80, rows: 24 },
                    launch_operation: None,
                },
            })
            .unwrap(),
        })
        .unwrap();
    let DaemonReply::Ok(reply) = reply else {
        panic!("terminal launch is synchronous");
    };
    let terminal: TerminalRef = serde_json::from_value(reply["terminal"].clone()).unwrap();
    assert_eq!(caches(&mut client, true)["removed"], 0);
    finish_input(&mut client, &terminal);
    assert!(observe_until(Duration::from_secs(10), || {
        matches!(client.request(DaemonRequest::Terminal { action:TerminalAction::Resync, payload:serde_json::to_value(TerminalRequest::Resync { terminal:terminal.clone() }).unwrap() }), Ok(DaemonReply::Ok(body)) if body["exited"] == 0)
    }));
    let applied = caches(&mut client, true);
    assert_eq!(applied["removed"], 1, "{applied}");
    assert!(!target.exists());
    assert!(root.join(".git").exists());
    assert_eq!(
        fs::read_to_string(root.join("README.md")).unwrap(),
        "fixture\n"
    );
    fs::create_dir(&target).unwrap();
    fs::write(target.join("source"), "tracked").unwrap();
    git(&root, &["add", "-f", "target/source"]);
    let abandoned = root
        .join(".usagi/cache-trash")
        .join(OperationId::new().to_string());
    fs::create_dir(&abandoned).unwrap();
    fs::write(abandoned.join("old"), "old cache").unwrap();
    assert_eq!(caches(&mut client, true)["removed"], 0);
    assert!(!abandoned.exists());
    assert!(target.join("source").exists());
    let cli = usagi_command(
        home.path(),
        Channel::Local,
        repo.path(),
        &[OsStr::new("session"), OsStr::new("cache")],
    )
    .output()
    .unwrap();
    assert!(
        cli.status.success(),
        "{}",
        String::from_utf8_lossy(&cli.stderr)
    );
    assert!(String::from_utf8_lossy(&cli.stdout).contains("queued"));
    assert!(observe_until(Duration::from_secs(10), || {
        matches!(client.request(DaemonRequest::Session {
            action: SessionAction::Cache,
            operation_id: OperationId::new().to_string(),
            payload: serde_json::json!({"status":true}),
        }), Ok(DaemonReply::Ok(body)) if body["state"] == "completed")
    }));
    fs::write(&config, "[session.cache_cleanup]\npaths = []\n").unwrap();
    assert_eq!(caches(&mut client, false)["enabled"], false);
}

#[test]
fn running_daemon_cleans_a_merged_orphan_branch_without_touching_active_sessions() {
    let _serial = serial();
    let repo = fixture_repo();
    let home = short_dir("usagi-clean-");
    let bin = home.path().join("bin");
    fs::create_dir(&bin).unwrap();
    let _daemon = start_daemon(repo.path(), home.path(), &bin, None);
    let data_dir = channel_data_dir(home.path());
    let mut client = client(&data_dir);
    let _ = available_scope(&mut client);
    git(repo.path(), &["branch", "usagi/orphan", "HEAD"]);

    let request = |client: &mut dyn DaemonClient, apply| {
        client
            .request(DaemonRequest::Session {
                action: SessionAction::Clean,
                operation_id: OperationId::new().to_string(),
                payload: serde_json::json!({"apply": apply, "force": false}),
            })
            .unwrap()
    };
    let DaemonReply::Ok(dry_run) = request(&mut client, false) else {
        panic!("clean inventory must be a synchronous observation")
    };
    assert!(
        dry_run["candidates"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| {
                item["kind"] == "branch"
                    && item["name"] == "usagi/orphan"
                    && item["protected"] == false
            })
    );

    let DaemonReply::Ok(applied) = request(&mut client, true) else {
        panic!("clean apply must report its completed result")
    };
    assert_eq!(applied["removed"], 1);
    assert!(
        !Command::new("git")
            .arg("-C")
            .arg(repo.path())
            .args(["show-ref", "--verify", "refs/heads/usagi/orphan"])
            .output()
            .unwrap()
            .status
            .success()
    );
    assert!(
        Command::new("git")
            .arg("-C")
            .arg(repo.path())
            .args(["show-ref", "--verify", "refs/heads/usagi/agent-e2e"])
            .output()
            .unwrap()
            .status
            .success()
    );
}

#[test]
fn cli_clean_removes_orphan_branches_while_daemon_is_running() {
    let _serial = serial();
    let repo = fixture_repo();
    let home = short_dir("usagi-clean-cli-");
    let outside = short_dir("usagi-clean-cwd-");
    let bin = home.path().join("bin");
    fs::create_dir(&bin).unwrap();
    let mut daemon = start_daemon(repo.path(), home.path(), &bin, None);
    let data_dir = channel_data_dir(home.path());
    let mut client = client(&data_dir);
    let _ = available_scope(&mut client);
    // Keep the orphan unmerged so the automatic non-force pass cannot race it.
    git(repo.path(), &["checkout", "-qb", "usagi/orphan"]);
    git(
        repo.path(),
        &["commit", "--allow-empty", "-qm", "unmerged orphan"],
    );
    git(repo.path(), &["checkout", "-"]);
    let foreign = outside.path().join("nested-session/submodule");
    git(
        repo.path(),
        &[
            "worktree",
            "add",
            "-b",
            "usagi/foreign",
            foreign.to_str().unwrap(),
        ],
    );
    let run = |args: &[&str]| {
        usagi_command(
            home.path(),
            Channel::Local,
            outside.path(),
            &args.iter().map(OsStr::new).collect::<Vec<_>>(),
        )
        .output()
        .unwrap()
    };
    let dry = run(&["clean", "--dry-run"]);
    assert!(
        dry.status.success(),
        "{}",
        String::from_utf8_lossy(&dry.stderr)
    );
    let output = String::from_utf8_lossy(&dry.stdout);
    assert!(output.contains("branch usagi/orphan"), "{output}");
    assert!(!output.contains("branch usagi/foreign"), "{output}");
    let protected = run(&["clean", "--apply"]);
    assert!(
        protected.status.success(),
        "{}",
        String::from_utf8_lossy(&protected.stderr)
    );
    assert!(String::from_utf8_lossy(&protected.stdout).contains("removed 0, protected 1"));

    // Another workspace inside the repository whose lifecycle document cannot
    // be read may register any session. The branch is then withheld — shown
    // with the state directory to repair, and kept even under `--force`.
    let nested = repo.path().canonicalize().unwrap().join("nested-workspace");
    fs::create_dir(&nested).unwrap();
    let other =
        usagi_core::infrastructure::workspace_state::resolve(&data_dir.join("daemon"), &nested)
            .unwrap();
    let document = other.dir().join("sessions.json");
    fs::write(&document, "{ not json").unwrap();
    for args in [
        &["clean", "--dry-run"][..],
        &["clean", "--apply", "--force"],
    ] {
        let withheld = run(args);
        assert!(!withheld.status.success(), "an unreadable lifecycle fails");
        let output = String::from_utf8_lossy(&withheld.stdout);
        assert!(
            output.contains("clean: orphan cleanup keeps 1 usagi/* branch(es)")
                && output.contains("(usagi/orphan)")
                && output.contains(other.dir().to_str().unwrap()),
            "{output}"
        );
        assert!(!output.contains("  branch usagi/orphan"), "{output}");
    }
    git(
        repo.path(),
        &["rev-parse", "--verify", "refs/heads/usagi/orphan"],
    );
    // A document that does not exist registers nothing: the branch is a
    // candidate again, though the inventory is still reported incomplete.
    fs::remove_file(&document).unwrap();
    let released = run(&["clean", "--dry-run"]);
    assert!(!released.status.success());
    let output = String::from_utf8_lossy(&released.stdout);
    assert!(output.contains("  branch usagi/orphan"), "{output}");
    assert!(!output.contains("orphan cleanup keeps"), "{output}");
    fs::remove_dir_all(other.dir()).unwrap();

    let applied = run(&["clean", "--apply", "--force"]);
    assert!(
        applied.status.success(),
        "{}",
        String::from_utf8_lossy(&applied.stderr)
    );
    assert!(String::from_utf8_lossy(&applied.stdout).contains("removed 1, protected 0, failed 0"));
    assert!(
        daemon.child.try_wait().unwrap().is_none(),
        "clean must not stop the daemon"
    );
    let refs = Command::new("git")
        .current_dir(repo.path())
        .args([
            "for-each-ref",
            "--format=%(refname:short)",
            "refs/heads/usagi/",
        ])
        .output()
        .unwrap();
    let refs = String::from_utf8_lossy(&refs.stdout);
    assert!(!refs.contains("usagi/orphan"));
    assert!(refs.contains("usagi/agent-e2e"));
    assert!(refs.contains("usagi/foreign"));
    drop(client);
    daemon_fixture::reap(home.path());
}

/// A mirror workspace root is not a repository: its sessions live in the
/// repositories it contains, and every one of them gets the session's
/// `usagi/<name>` branch. A branch or a worktree registration that a removed
/// session left behind in one of those is therefore only reachable by
/// enumerating them, the way session teardown does.
#[test]
#[allow(clippy::too_many_lines)] // One daemon owns the mirror workspace through inventory, protected apply, forced apply and the unforced reclaim.
fn clean_reclaims_orphan_resources_in_the_nested_repositories_of_a_mirror_workspace() {
    let _serial = serial();
    let workspace = short_dir("usagi-clm-ws-");
    let root = workspace.path().canonicalize().unwrap();
    let alpha = root.join("alpha");
    let beta = root.join("group/beta");
    for repo in [&alpha, &beta] {
        fs::create_dir_all(repo).unwrap();
        init_fixture_repo(repo);
    }
    // A session tree that vanished while one repository still registers its
    // checkout, as an interrupted teardown leaves it.
    let stale = root.join(".usagi/sessions/stale/group/beta");
    git(
        &beta,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "usagi/stale",
            stale.to_str().unwrap(),
        ],
    );
    fs::remove_dir_all(root.join(".usagi")).unwrap();

    let home = short_dir("usagi-clm-");
    let outside = short_dir("usagi-clm-cwd-");
    let bin = home.path().join("bin");
    fs::create_dir(&bin).unwrap();
    let mut daemon = start_daemon(&root, home.path(), &bin, None);
    let data_dir = channel_data_dir(home.path());
    let mut client = client(&data_dir);
    let _ = available_scope(&mut client);
    // Keep the orphans unmerged so the automatic non-force pass cannot race them.
    for repo in [&alpha, &beta] {
        git(repo, &["checkout", "-qb", "usagi/orphan"]);
        git(repo, &["commit", "--allow-empty", "-qm", "unmerged orphan"]);
        git(repo, &["checkout", "-q", "-"]);
    }

    let DaemonReply::Ok(inventory) = client
        .request(DaemonRequest::Session {
            action: SessionAction::Clean,
            operation_id: OperationId::new().to_string(),
            payload: serde_json::json!({"apply": false, "force": false}),
        })
        .unwrap()
    else {
        panic!("clean inventory must be a synchronous observation")
    };
    let orphan_repositories = inventory["candidates"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item["kind"] == "branch" && item["name"] == "usagi/orphan")
        .map(|item| PathBuf::from(item["repository"].as_str().unwrap()))
        .collect::<Vec<_>>();
    assert_eq!(orphan_repositories, [alpha.clone(), beta.clone()]);

    let run = |args: &[&str]| {
        usagi_command(
            home.path(),
            Channel::Local,
            outside.path(),
            &args.iter().map(OsStr::new).collect::<Vec<_>>(),
        )
        .output()
        .unwrap()
    };
    let dry = run(&["clean", "--dry-run"]);
    assert!(
        dry.status.success(),
        "{}",
        String::from_utf8_lossy(&dry.stderr)
    );
    let output = String::from_utf8_lossy(&dry.stdout);
    for expected in [
        format!(
            "branch usagi/orphan in {} [force required]",
            alpha.display()
        ),
        format!("branch usagi/orphan in {} [force required]", beta.display()),
        format!(
            "worktree {} in {} [force required]",
            stale.display(),
            beta.display()
        ),
        format!("branch usagi/stale in {} [force required]", beta.display()),
    ] {
        assert!(output.contains(&expected), "{expected}\n{output}");
    }
    assert!(!output.contains("usagi/agent-e2e"), "{output}");

    let protected = run(&["clean", "--apply"]);
    assert!(
        protected.status.success(),
        "{}",
        String::from_utf8_lossy(&protected.stderr)
    );
    let output = String::from_utf8_lossy(&protected.stdout);
    assert!(output.contains("removed 0, protected 4"), "{output}");

    let applied = run(&["clean", "--apply", "--force"]);
    let output = String::from_utf8_lossy(&applied.stdout);
    assert!(
        applied.status.success(),
        "{output}\n{}",
        String::from_utf8_lossy(&applied.stderr)
    );
    assert!(
        output.contains("removed 4, protected 0, failed 0"),
        "{output}"
    );
    assert!(
        daemon.child.try_wait().unwrap().is_none(),
        "clean must not stop the daemon"
    );
    for repo in [&alpha, &beta] {
        let refs = Command::new("git")
            .current_dir(repo)
            .args([
                "for-each-ref",
                "--format=%(refname:short)",
                "refs/heads/usagi/",
            ])
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&refs.stdout), "usagi/agent-e2e\n");
        let worktrees = Command::new("git")
            .current_dir(repo)
            .args(["worktree", "list", "--porcelain"])
            .output()
            .unwrap();
        let worktrees = String::from_utf8_lossy(&worktrees.stdout);
        assert!(!worktrees.contains("sessions/stale"), "{worktrees}");
        assert!(worktrees.contains("sessions/agent-e2e"), "{worktrees}");
    }

    // A merged branch left behind by an earlier teardown needs no force, so the
    // daemon's own non-force pass reclaims it. The periodic pass may win the
    // race against this request; either way the branch is gone afterwards.
    git(&alpha, &["branch", "usagi/leaked", "HEAD"]);
    client
        .request(DaemonRequest::Session {
            action: SessionAction::Clean,
            operation_id: OperationId::new().to_string(),
            payload: serde_json::json!({"apply": true, "force": false}),
        })
        .unwrap();
    assert!(
        !Command::new("git")
            .current_dir(&alpha)
            .args(["show-ref", "--verify", "--quiet", "refs/heads/usagi/leaked"])
            .status()
            .unwrap()
            .success()
    );
    drop(client);
    daemon_fixture::reap(home.path());
    daemon.child.wait().unwrap();

    // With no daemon holding the workspace fence the CLI removes the resources
    // itself, in the nested repository each one belongs to.
    let offline = root.join(".usagi/sessions/offline/group/beta");
    git(
        &beta,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "usagi/offline",
            offline.to_str().unwrap(),
        ],
    );
    git(&alpha, &["branch", "usagi/offline", "HEAD"]);
    let applied = run(&["clean", "--apply"]);
    let output = String::from_utf8_lossy(&applied.stdout);
    assert!(
        applied.status.success(),
        "{output}\n{}",
        String::from_utf8_lossy(&applied.stderr)
    );
    assert!(
        output.contains("removed 3, protected 0, failed 0"),
        "{output}"
    );
    assert!(!offline.exists());
    for repo in [&alpha, &beta] {
        let refs = Command::new("git")
            .current_dir(repo)
            .args([
                "for-each-ref",
                "--format=%(refname:short)",
                "refs/heads/usagi/",
            ])
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&refs.stdout), "usagi/agent-e2e\n");
    }
    // The CLI worked without a daemon and started none.
    daemon_fixture::reap(home.path());
}

/// Git keeps the registration of a locked worktree through a single `--force`,
/// so an orphan that is locked is only reclaimed by `clean --apply --force`,
/// which overrides the lock and records that it did. Without `--force` the lock
/// is the answer and nothing is unlocked. `nested` places the repository below
/// a mirror workspace root; otherwise the workspace root is the repository. The
/// calling test holds the heavy E2E lane.
#[allow(clippy::too_many_lines)] // One daemon carries the workspace through the delegated half and then the offline half of the same refusal-and-override sequence.
fn forced_clean_overrides_a_locked_orphan_worktree(nested: bool) {
    let workspace = short_dir("usagi-cll-ws-");
    let root = workspace.path().canonicalize().unwrap();
    let relative = if nested { "alpha" } else { "" };
    let repository = usagi_core::infrastructure::git::join_repository(&root, Path::new(relative));
    fs::create_dir_all(&repository).unwrap();
    init_fixture_repo(&repository);

    let home = short_dir("usagi-cll-");
    let outside = short_dir("usagi-cll-cwd-");
    let bin = home.path().join("bin");
    fs::create_dir(&bin).unwrap();
    let mut daemon = start_daemon(&root, home.path(), &bin, None);
    let data_dir = channel_data_dir(home.path());
    let mut client = Some(client(&data_dir));
    let _ = available_scope(client.as_mut().unwrap());

    let run = |args: &[&str]| {
        let output = usagi_command(
            home.path(),
            Channel::Local,
            outside.path(),
            &args.iter().map(OsStr::new).collect::<Vec<_>>(),
        )
        .output()
        .unwrap();
        (
            output.status.success(),
            format!(
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            ),
        )
    };
    let orphan = usagi_core::infrastructure::git::join_repository(
        &root.join(".usagi/sessions/locked"),
        Path::new(relative),
    );
    let registration = || {
        let listing = Command::new("git")
            .current_dir(&repository)
            .args(["worktree", "list", "--porcelain"])
            .output()
            .unwrap();
        let listing = String::from_utf8_lossy(&listing.stdout).into_owned();
        let header = format!("worktree {}", orphan.display());
        listing
            .split("\n\n")
            .find(|entry| entry.lines().next() == Some(header.as_str()))
            .map(str::to_owned)
    };
    let overrides = || {
        let logs = fs::read_dir(data_dir.join("logs")).map_or_else(
            |_| String::new(),
            |entries| {
                entries
                    .map(|entry| fs::read_to_string(entry.unwrap().path()).unwrap())
                    .collect()
            },
        );
        logs.matches("forced cleanup overrides git for").count()
    };

    // First with the daemon holding the workspace, so the CLI delegates each
    // removal to it; then offline, where the CLI removes the resources itself.
    for delegated in [true, false] {
        git(
            &repository,
            &[
                "worktree",
                "add",
                "-q",
                "--lock",
                "-b",
                "usagi/locked",
                orphan.to_str().unwrap(),
            ],
        );
        let before = overrides();

        // The branch stays too: the worktree that could not be removed still
        // has it checked out.
        let (success, output) = run(&["clean", "--apply"]);
        assert!(!success, "{output}");
        assert!(
            output.contains("removed 0, protected 0, failed 2"),
            "{output}"
        );
        let entry = registration().expect("the locked worktree stays registered");
        assert!(entry.contains("\nlocked"), "{entry}");
        assert!(orphan.join("README.md").is_file());
        assert_eq!(overrides(), before);

        let (success, output) = run(&["clean", "--apply", "--force"]);
        assert!(success, "{output}");
        assert!(
            output.contains("removed 2, protected 0, failed 0"),
            "{output}"
        );
        assert_eq!(registration(), None);
        assert!(!orphan.exists());
        let refs = Command::new("git")
            .current_dir(&repository)
            .args([
                "for-each-ref",
                "--format=%(refname:short)",
                "refs/heads/usagi/",
            ])
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&refs.stdout), "usagi/agent-e2e\n");
        assert_eq!(overrides(), before + 1);

        if delegated {
            assert!(
                daemon.child.try_wait().unwrap().is_none(),
                "clean must not stop the daemon"
            );
            drop(client.take());
            daemon_fixture::reap(home.path());
            daemon.child.wait().unwrap();
        }
    }
    // The offline half worked without a daemon and started none.
    daemon_fixture::reap(home.path());
}

#[test]
fn forced_clean_overrides_a_locked_orphan_worktree_of_a_single_repository() {
    let _serial = serial();
    forced_clean_overrides_a_locked_orphan_worktree(false);
}

#[test]
fn forced_clean_overrides_a_locked_orphan_worktree_of_a_mirror_workspace() {
    let _serial = serial();
    forced_clean_overrides_a_locked_orphan_worktree(true);
}

#[test]
fn targeted_daemon_cleanup_does_not_expand_to_other_orphans() {
    let _serial = serial();
    let repo = fixture_repo();
    let home = short_dir("usagi-clean-target-");
    let bin = home.path().join("bin");
    fs::create_dir(&bin).unwrap();
    let _daemon = start_daemon(repo.path(), home.path(), &bin, None);
    let mut client = client(&channel_data_dir(home.path()));
    let _ = available_scope(&mut client);
    git(repo.path(), &["checkout", "-qb", "usagi/selected"]);
    git(repo.path(), &["commit", "--allow-empty", "-qm", "unmerged"]);
    git(repo.path(), &["branch", "usagi/other"]);
    git(repo.path(), &["checkout", "-"]);
    let target = serde_json::json!({"kind": "branch", "name": "usagi/selected"});
    let request = |client: &mut dyn DaemonClient, target: serde_json::Value| {
        client.request(DaemonRequest::Session {
            action: SessionAction::Clean,
            operation_id: OperationId::new().to_string(),
            payload: serde_json::json!({"apply": true, "force": true, "target": target}),
        })
    };
    let DaemonReply::Ok(result) = request(&mut client, target.clone()).unwrap() else {
        panic!("synchronous result")
    };
    assert_eq!(result["target"], target);
    assert_eq!(result["removed"], 1);
    assert_eq!(result["candidates"].as_array().unwrap().len(), 1);
    assert!(request(&mut client, target).is_err());
    assert!(
        request(
            &mut client,
            serde_json::json!({"kind":"branch", "name":"usagi/agent-e2e"})
        )
        .is_err()
    );
    assert!(request(&mut client, serde_json::json!({"kind":"unknown"})).is_err());
    git(
        repo.path(),
        &["show-ref", "--verify", "refs/heads/usagi/other"],
    );
    drop(client);
    daemon_fixture::reap(home.path());
}

fn launch_intent(
    workspace: WorkspaceId,
    session: SessionId,
    profile: Option<&str>,
) -> AgentLaunchIntent {
    AgentLaunchIntent {
        workspace,
        session: Some(session),
        profile: profile.map(|value| AgentProfileId::new(value).unwrap()),
        model: None,
    }
}

/// The digest a client computes for its own request, so an answer that means
/// another intent cannot be correlated to it (#522).
fn expected_digest(intent: &AgentLaunchIntent) -> String {
    usagi_core::infrastructure::ipc::agent_operation_digest(
        &usagi_core::infrastructure::ipc::agent_launch_semantic_key(intent),
    )
}

/// Assert that one Agent answer states the operation it belongs to and the digest
/// of the intent it was admitted for.
fn assert_agent_identity(body: &serde_json::Value, operation: &str, intent: &AgentLaunchIntent) {
    assert_eq!(
        body["operation_id"], *operation,
        "every Agent answer names its own operation"
    );
    assert_eq!(
        body["semantic_digest"],
        serde_json::Value::String(expected_digest(intent)),
        "every Agent answer carries the digest of the intent it was admitted for"
    );
}

fn launch(
    client: &mut impl DaemonClient,
    workspace: WorkspaceId,
    session: SessionId,
    profile: Option<&str>,
) -> (String, TerminalRef) {
    let operation = OperationId::new().to_string();
    let intent = launch_intent(workspace, session, profile);
    let reply = client
        .request(DaemonRequest::Agent {
            operation_id: operation.clone(),
            intent: intent.clone(),
        })
        .expect("fixture Codex is admitted");
    let DaemonReply::Accepted {
        operation_id: accepted,
        body,
        ..
    } = reply
    else {
        panic!("launch must be accepted before its PTY exits: {reply:?}");
    };
    assert_eq!(
        accepted, operation,
        "admission preserves the client operation ID"
    );
    assert_agent_identity(&body, &operation, &intent);
    assert_eq!(
        body["completed"], false,
        "an admission is not offered as the durable final"
    );
    (
        operation,
        serde_json::from_value(body["terminal"].clone()).unwrap(),
    )
}

fn attach_response(client: &mut impl DaemonClient, terminal: &TerminalRef) -> serde_json::Value {
    let reply = client
        .request(DaemonRequest::Terminal {
            action: TerminalAction::Attach,
            payload: serde_json::to_value(TerminalRequest::Attach {
                terminal: terminal.clone(),
                geometry: None,
            })
            .unwrap(),
        })
        .expect("terminal attaches through root IPC");
    let DaemonReply::Ok(body) = reply else {
        panic!("terminal request must not be an operation admission");
    };
    body
}

fn attach(client: &mut impl DaemonClient, terminal: &TerminalRef) -> u64 {
    attach_response(client, terminal)["subscription"]
        .as_u64()
        .expect("subscription id")
}

/// The screen a revision 2 snapshot restores to, rendered as retained rows.
///
/// A negotiated checkpoint connection never receives a raw tail, so this asserts
/// the frame's shape (one payload, complete at `output_offset`) before restoring
/// the daemon's authoritative screen through the shared parser.
fn restored_screen(snapshot: &serde_json::Value) -> Vec<String> {
    use usagi_core::usecase::vt_screen::{ScreenCheckpoint, VtScreen};

    assert!(
        snapshot["replay"].is_null(),
        "a revision 2 frame carries only the checkpoint"
    );
    assert_eq!(
        snapshot["base_offset"], snapshot["output_offset"],
        "a checkpoint is complete at output_offset"
    );
    let checkpoint: ScreenCheckpoint = serde_json::from_value(snapshot["screen"].clone())
        .expect("revision 2 snapshot carries a screen checkpoint");
    VtScreen::from_checkpoint(&checkpoint)
        .expect("the daemon checkpoint restores")
        .cells_with_scrollback()
}

/// Whether any restored row contains `text`.
fn screen_contains(rows: &[String], text: &str) -> bool {
    rows.iter().any(|row| row.contains(text))
}

/// Wait for the fixture process itself to publish a screen marker before
/// driving its stdin. PTY echo can make an early write visible before the
/// child has reached its read loop, which is not process readiness.
fn wait_for_terminal_text(client: &mut impl DaemonClient, terminal: &TerminalRef, expected: &str) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let DaemonReply::Ok(snapshot) = client
            .request(DaemonRequest::Terminal {
                action: TerminalAction::Resync,
                payload: serde_json::to_value(TerminalRequest::Resync {
                    terminal: terminal.clone(),
                })
                .unwrap(),
            })
            .expect("the fixture terminal remains readable")
        else {
            unreachable!()
        };
        let rows = restored_screen(&snapshot);
        if screen_contains(&rows, expected) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "fixture terminal did not publish {expected:?}: {rows:?}"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

/// Poll the durable final of one Agent launch, then read it once more.
///
/// `ResponseOutcome::Ok` carries no envelope operation identity, so the final and
/// the cached replay a reconnecting client reads must both state the operation and
/// the semantic digest in their body — and state them identically (#522).
fn wait_for_agent_completion(
    client: &mut impl DaemonClient,
    operation: &str,
    workspace: WorkspaceId,
    session: SessionId,
    profile: Option<&str>,
) -> serde_json::Value {
    let intent = launch_intent(workspace, session, profile);
    let request = || DaemonRequest::Agent {
        operation_id: operation.to_owned(),
        intent: intent.clone(),
    };
    let deadline = Instant::now() + Duration::from_secs(5);
    let body = loop {
        match client.request(request()) {
            Ok(DaemonReply::Ok(body)) if body["completed"] == true => break body,
            Ok(DaemonReply::Accepted { body, .. }) => {
                assert_agent_identity(&body, operation, &intent);
            }
            other => panic!("unexpected final replay: {other:?}"),
        }
        assert!(Instant::now() < deadline, "fixture Agent did not exit");
        thread::sleep(Duration::from_millis(20));
    };
    assert_agent_identity(&body, operation, &intent);
    let Ok(DaemonReply::Ok(replayed)) = client.request(request()) else {
        panic!("a completed operation replays its durable final");
    };
    assert_eq!(
        replayed, body,
        "the cached replay is the same identity-bearing final"
    );
    body
}

fn resume(
    client: &mut impl DaemonClient,
    workspace: WorkspaceId,
    session: SessionId,
) -> (
    String,
    TerminalRef,
    usagi_core::domain::agent::AgentResumeTarget,
) {
    resume_mode(client, workspace, session, None)
}

fn resume_mode(
    client: &mut impl DaemonClient,
    workspace: WorkspaceId,
    session: SessionId,
    headless_prompt: Option<&str>,
) -> (
    String,
    TerminalRef,
    usagi_core::domain::agent::AgentResumeTarget,
) {
    let inventory = client
        .request(DaemonRequest::AgentInventory {
            workspace,
            caller_context: None,
        })
        .expect("Agent inventory is available");
    let body = match inventory {
        DaemonReply::Accepted { body, .. } | DaemonReply::Ok(body) => body,
    };
    let inventory: usagi_core::domain::agent::AgentInventory =
        serde_json::from_value(body).expect("Agent inventory is valid");
    let mut targets = inventory.resumable.into_iter().filter_map(|item| {
        item.available
            .then_some(item.target)
            .flatten()
            .filter(|target| target.session_id == Some(session))
    });
    let target = targets
        .next()
        .expect("one exact session target is available");
    assert!(
        targets.next().is_none(),
        "resume target must be unambiguous"
    );
    let operation = OperationId::new().to_string();
    let request = if let Some(prompt) = headless_prompt {
        DaemonRequest::ResumeAgentHeadless {
            operation_id: operation.clone(),
            target: target.clone(),
            prompt: prompt.to_owned(),
            caller_context: None,
        }
    } else {
        DaemonRequest::ResumeAgent {
            operation_id: operation.clone(),
            target: target.clone(),
            caller_context: None,
        }
    };
    let reply = client
        .request(request)
        .expect("captured conversation resumes through root IPC");
    let DaemonReply::Accepted { body, .. } = reply else {
        panic!("resume must be admitted as a daemon operation")
    };
    (
        operation,
        serde_json::from_value(body["terminal"].clone()).unwrap(),
        target,
    )
}

fn wait_for_resume_completion(
    client: &mut impl DaemonClient,
    operation: &str,
    target: &usagi_core::domain::agent::AgentResumeTarget,
) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let reply = client
            .request(DaemonRequest::ResumeAgent {
                operation_id: operation.to_owned(),
                target: target.clone(),
                caller_context: None,
            })
            .expect("resume replay is available");
        let body = match reply {
            DaemonReply::Accepted { body, .. } | DaemonReply::Ok(body) => body,
        };
        if body["completed"] == true {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "resumed fixture Agent did not exit"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

fn safe_readiness_error(error: ClientError, guidance: &str) {
    let ClientError::Protocol(error) = error else {
        panic!("readiness failure must be a daemon protocol error");
    };
    assert_eq!(error.code, ErrorCode::Unavailable);
    assert!(error.message.contains(guidance), "{error:?}");
    for private in ["PATH", "codex login status", "credential", "token", "argv"] {
        assert!(
            !error.message.contains(private),
            "leaked {private}: {error:?}"
        );
    }
}

#[test]
fn root_ipc_pre_handshake_cap_deadline_fairness_and_shutdown_are_bounded() {
    let _serial = serial();
    let repo = fixture_repo();
    let home = short_dir("usagi-");
    let bin = home.path().join("bin");
    fs::create_dir(&bin).unwrap();
    let mut daemon = start_daemon(repo.path(), home.path(), &bin, None);
    let data_dir = channel_data_dir(home.path());

    // A complete real hello proves publication before the raw peers race the
    // accept loop. Dropping it also gives the next accept a worker to reap, so
    // historical connections cannot be mistaken for the attack population.
    drop(client(&data_dir));
    let limit = usagi_daemon::usecase::authority::pre_handshake::PRE_HANDSHAKE_CONNECTION_LIMIT;
    let mut stalled = Vec::with_capacity(limit);
    for index in 0..limit {
        let mut stream = raw_connection(&data_dir);
        match index {
            // No prefix, a partial prefix, and a declared body that never
            // completes all consume the same absolute pre-handshake budget.
            1 => stream.write_all(&[0, 0]).unwrap(),
            2 => {
                stream.write_all(&16_u32.to_be_bytes()).unwrap();
                stream.write_all(b"{").unwrap();
            }
            _ => {}
        }
        stalled.push(stream);
    }

    // Observe cap exhaustion from the socket itself. A refused peer is closed
    // before any worker is spawned and receives no incompatible bootstrap frame.
    let mut over_cap = raw_connection(&data_dir);
    assert!(
        observe_until(Duration::from_secs(1), || connection_closed(&mut over_cap)),
        "the connection above the pre-handshake cap was not refused promptly"
    );
    // A well-formed client arriving while the cap is occupied is failed closed
    // promptly rather than parked behind the incomplete peers. It may win a
    // slot if a deadline expires concurrently; either outcome is bounded.
    let start = Instant::now();
    let during_stream = raw_connection(&data_dir);
    during_stream
        .set_read_timeout(Some(Duration::from_secs(1)))
        .unwrap();
    during_stream
        .set_write_timeout(Some(Duration::from_secs(1)))
        .unwrap();
    let during = IpcClient::connect(
        during_stream,
        client_incarnation().to_owned(),
        OperationId::new().to_string(),
        ClientPolicy::cli(),
        shipping_build_identity(),
        daemon_fixture::client_workspace(&data_dir),
    );
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "a normal client was parked behind incomplete handshakes"
    );
    drop(during);

    // All three incomplete-frame forms, and every other stalled peer, are
    // closed by the one completion deadline. This observation loop is the test
    // clock; no fixed sleep is treated as evidence of cleanup.
    assert!(
        observe_until(Duration::from_secs(5), || stalled
            .iter_mut()
            .all(connection_closed)),
        "pre-handshake sockets survived their completion deadline"
    );

    // Capacity released by those deadlines is immediately fair to a real
    // protocol client, whose successful hello also checks generation,
    // workspace, capability, and credential behavior remained intact.
    // Bounded at the fairness window itself. The readiness wait retries a
    // pre-handshake refusal — which is exactly the regression measured here — so
    // leaving it on the default 60 s budget would turn "permits are never
    // released" into a socket-publication timeout a minute later instead of this
    // assertion.
    let fair_start = Instant::now();
    drop(client_ready(
        &data_dir,
        Duration::from_secs(5),
        None,
        "return pre-handshake capacity to a normal client",
    ));
    assert!(
        fair_start.elapsed() < Duration::from_secs(5),
        "a normal client did not recover after pre-handshake capacity returned"
    );

    // Fill the product-owned permit set again. Observing the next socket's EOF
    // proves the accept loop reached capacity without relying on an OS-wide
    // process/thread census. Every admitted socket is also registered in the
    // product-owned ClientWorkers barrier; its injected outstanding contract is
    // covered in the runtime unit test alongside the permit counter.
    let mut shutdown_peers = Vec::with_capacity(limit);
    for _ in 0..limit {
        let mut stream = raw_connection(&data_dir);
        stream.write_all(&[0]).unwrap();
        shutdown_peers.push(stream);
    }
    let mut shutdown_over_cap = raw_connection(&data_dir);
    assert!(
        observe_until(Duration::from_secs(1), || {
            connection_closed(&mut shutdown_over_cap)
        }),
        "shutdown fixture never observed a saturated pre-handshake permit set"
    );

    // SIGTERM must unblock and join the admitted workers. Process exit is the
    // composition-root join barrier; EOF on every peer proves their sockets
    // were closed rather than abandoned with the child.
    assert!(
        daemon.terminate_and_wait(Duration::from_secs(5)),
        "daemon shutdown did not unblock and join the waiting handshake worker"
    );
    assert!(
        observe_until(Duration::from_secs(1), || shutdown_peers
            .iter_mut()
            .all(connection_closed)),
        "shutdown left an admitted socket open"
    );
}

#[test]
fn root_ipc_fixture_codex_survives_disconnect_and_replays_final() {
    let _serial = serial();
    let repo = fixture_repo();
    let home = short_dir("usagi-");
    let bin = home.path().join("bin");
    let count = home.path().join("spawn-count");
    write_codex(&bin, &count, 0);
    let _daemon = start_daemon(repo.path(), home.path(), &bin, None);
    let data_dir = channel_data_dir(home.path());
    let mut first = client(&data_dir);
    let (workspace, session, _) = available_scope(&mut first);

    // Omitted profile and explicit `codex` both resolve through the root's
    // Codex default/registry path.  The omitted launch drives the full stream.
    let (operation, terminal) = launch(&mut first, workspace, session, None);
    let DaemonReply::Ok(observation) = first
        .request(DaemonRequest::AgentWorkspaceObservation { workspace })
        .expect("the Garden observation is a read-only Agent request")
    else {
        panic!("the workspace observation is synchronous");
    };
    let observation: AgentWorkspaceObservation = serde_json::from_value(observation).unwrap();
    assert_eq!(observation.inventory.workspace_id, workspace);
    assert!(
        observation
            .inventory
            .runtimes
            .iter()
            .any(|runtime| runtime.runtime.terminal == terminal)
    );
    assert!(observation.session_statuses.contains_key(&session));
    thread::sleep(Duration::from_millis(100));
    let subscription = attach(&mut first, &terminal);
    first
        .request(DaemonRequest::Terminal {
            action: TerminalAction::Detach,
            payload: serde_json::to_value(TerminalRequest::Detach {
                terminal: terminal.clone(),
                subscription,
            })
            .unwrap(),
        })
        .unwrap();
    drop(first); // connection teardown must only drop this subscription.

    let mut reattached = client(&data_dir);
    let subscription = attach(&mut reattached, &terminal);
    reattached
        .request(DaemonRequest::Terminal {
            action: TerminalAction::Input,
            payload: serde_json::to_value(TerminalRequest::Input {
                terminal: terminal.clone(),
                subscription,
                input_seq: 0,
                input_operation: None,
                bytes: b"go\n".to_vec(),
            })
            .unwrap(),
        })
        .unwrap();

    let final_body =
        wait_for_agent_completion(&mut reattached, &operation, workspace, session, None);
    let replay: TerminalRef = serde_json::from_value(final_body["terminal"].clone()).unwrap();
    assert_eq!(replay, terminal);
    let snapshot = reattached
        .request(DaemonRequest::Terminal {
            action: TerminalAction::Resync,
            payload: serde_json::to_value(TerminalRequest::Resync {
                terminal: terminal.clone(),
            })
            .unwrap(),
        })
        .unwrap();
    let DaemonReply::Ok(snapshot) = snapshot else {
        unreachable!()
    };
    assert_eq!(snapshot["exited"], 0);
    let rows = restored_screen(&snapshot);
    assert!(screen_contains(&rows, "ready"), "{rows:?}");
    assert!(screen_contains(&rows, "input:go"), "{rows:?}");
    let durable = serde_json::to_string(&durable_records(&data_dir)).unwrap();
    assert!(durable.contains("provider_structured"), "{durable}");

    let (resume_operation, resumed_terminal, resume_target) =
        resume(&mut reattached, workspace, session);
    assert_ne!(terminal, resumed_terminal);
    let resumed_subscription = attach(&mut reattached, &resumed_terminal);
    reattached
        .request(DaemonRequest::Terminal {
            action: TerminalAction::Input,
            payload: serde_json::to_value(TerminalRequest::Input {
                terminal: resumed_terminal,
                subscription: resumed_subscription,
                input_seq: 0,
                input_operation: None,
                bytes: b"done\n".to_vec(),
            })
            .unwrap(),
        })
        .unwrap();
    assert_ne!(operation, resume_operation);
    wait_for_resume_completion(&mut reattached, &resume_operation, &resume_target);
    assert_eq!(fs::read_to_string(count).unwrap().lines().count(), 2);
}

#[test]
fn root_ipc_missing_codex_is_refused_safely_and_redacted() {
    let _serial = serial();
    let repo = fixture_repo();
    let home = short_dir("usagi-");
    let bin = home.path().join("bin");
    let count = home.path().join("spawn-count");
    fs::create_dir(&bin).unwrap();
    let _daemon = start_daemon(repo.path(), home.path(), &bin, None);
    let data_dir = channel_data_dir(home.path());
    let mut client = client(&data_dir);
    let (workspace, session, _) = available_scope(&mut client);
    let operation = OperationId::new().to_string();
    let request = || DaemonRequest::Agent {
        operation_id: operation.clone(),
        intent: AgentLaunchIntent {
            workspace,
            session: Some(session),
            profile: Some(AgentProfileId::new("codex").unwrap()),
            model: None,
        },
    };
    safe_readiness_error(client.request(request()).unwrap_err(), "install it");
    safe_readiness_error(client.request(request()).unwrap_err(), "install it");
    assert!(!count.exists(), "readiness failure must not spawn the PTY");
}

/// A hand-opened Agent pane starts a signed-out CLI so the user can sign in
/// inside it; nothing is typed into its login screen.
#[test]
fn root_ipc_manual_launch_starts_a_signed_out_codex_for_in_pane_sign_in() {
    let _serial = serial();
    let repo = fixture_repo();
    let home = short_dir("usagi-");
    let bin = home.path().join("bin");
    let count = home.path().join("spawn-count");
    write_codex(&bin, &count, 1);
    let _daemon = start_daemon(repo.path(), home.path(), &bin, None);
    let data_dir = channel_data_dir(home.path());
    let mut client = client(&data_dir);
    let (workspace, session, _) = available_scope(&mut client);
    launch(&mut client, workspace, session, Some("codex"));
    wait_for_spawns(&count, 1);
}

/// A prompt queued for the scope would be typed into a signed-out CLI's login
/// screen, so even a hand-opened launch refuses it without spawning, and keeps
/// the prompt for the launch after the user signs in.
#[test]
fn root_ipc_manual_launch_refuses_a_signed_out_codex_while_a_prompt_is_queued() {
    let _serial = serial();
    let repo = fixture_repo();
    let home = short_dir("usagi-");
    let bin = home.path().join("bin");
    let count = home.path().join("spawn-count");
    write_codex(&bin, &count, 1);
    let _daemon = start_daemon(repo.path(), home.path(), &bin, None);
    let data_dir = channel_data_dir(home.path());
    let mut client = client(&data_dir);
    let (workspace, session, _) = available_scope(&mut client);
    let queued = client
        .request(DaemonRequest::Session {
            action: SessionAction::Prompt,
            operation_id: OperationId::new().to_string(),
            payload: serde_json::json!({
                "name": "agent-e2e",
                "prompt": "must wait for sign-in",
                "mode": "queue",
            }),
        })
        .expect("a prompt is queued for the next launch");
    let body = match queued {
        DaemonReply::Accepted { body, .. } | DaemonReply::Ok(body) => body,
    };
    assert_eq!(body["delivered_to"], "queue");
    let refused = client
        .request(DaemonRequest::Agent {
            operation_id: OperationId::new().to_string(),
            intent: launch_intent(workspace, session, Some("codex")),
        })
        .unwrap_err();
    safe_readiness_error(refused, "sign in with the CLI");
    assert!(!count.exists(), "a refused launch must not spawn the PTY");
}

#[test]
fn hung_readiness_keeps_owner_io_available_and_probe_population_bounded() {
    let _serial = serial();
    let repo = fixture_repo();
    let home = short_dir("usagi-");
    let bin = home.path().join("bin");
    let count = home.path().join("spawn-count");
    let hang = home.path().join("hang-readiness");
    let probes = home.path().join("probe-pids");
    write_switchable_hung_codex(&bin, &count, &hang, &probes);
    let mut daemon = start_daemon(repo.path(), home.path(), &bin, None);
    let data_dir = channel_data_dir(home.path());
    let mut foreground = client(&data_dir);
    let (workspace, session, _) = available_scope(&mut foreground);
    let (_, terminal) = launch(&mut foreground, workspace, session, None);
    let subscription = attach(&mut foreground, &terminal);
    fs::write(&hang, "hang").unwrap();

    // Complete every handshake before the burst: otherwise a delayed worker
    // can enter `client` after shutdown and retry a stopped daemon for 60s.
    let clients: Vec<_> = (0..6).map(|_| client(&data_dir)).collect();
    let mut launches = Vec::new();
    for mut client in clients {
        launches.push(thread::spawn(move || {
            client.request(DaemonRequest::Agent {
                operation_id: OperationId::new().to_string(),
                intent: launch_intent(workspace, session, None),
            })
        }));
    }
    assert!(
        observe_until(Duration::from_secs(1), || probes.is_file()),
        "hung readiness fixture did not start"
    );

    let available = Instant::now();
    foreground
        .request(DaemonRequest::AgentInventory {
            workspace,
            caller_context: None,
        })
        .expect("Agent inventory remains available during readiness");
    foreground
        .request(DaemonRequest::Terminal {
            action: TerminalAction::Input,
            payload: serde_json::to_value(TerminalRequest::Input {
                terminal,
                subscription,
                input_seq: 0,
                input_operation: None,
                bytes: b"done\n".to_vec(),
            })
            .unwrap(),
        })
        .expect("existing Agent terminal input remains available during readiness");
    assert!(
        available.elapsed() < Duration::from_secs(1),
        "owner operations waited for readiness"
    );

    // Shutdown must cancel the in-flight probe and reap its child without
    // waiting for the longer provider deadline. This also proves that the
    // shipping daemon passes its own shutdown flag to the readiness runner.
    assert!(
        daemon.terminate_and_wait(Duration::from_secs(5)),
        "shutdown waited for the readiness deadline instead of cancelling the probe"
    );
    for launch in launches {
        let _ = launch.join().unwrap();
    }
    let pids = fs::read_to_string(&probes).unwrap();
    assert_eq!(
        pids.lines().count(),
        1,
        "concurrent launch burst exceeded one probe for its provider"
    );
    let pid = pids.trim().parse::<libc::pid_t>().unwrap();
    // SAFETY: signal 0 only observes whether the recorded fixture PID remains.
    assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::ESRCH)
    );
}

/// An agent phase report is routed to the Agent owner over the real socket.
/// A process outside the live Agent process group is refused before its
/// credential can bind the report to a runtime.
#[test]
fn root_ipc_agent_phase_report_without_a_live_credential_fails_closed() {
    let _serial = serial();
    let repo = fixture_repo();
    let home = short_dir("usagi-");
    let bin = home.path().join("bin");
    fs::create_dir(&bin).unwrap();
    let _daemon = start_daemon(repo.path(), home.path(), &bin, None);
    let mut client = client(&channel_data_dir(home.path()));

    let forged = client
        .request(DaemonRequest::AgentPhaseReport {
            phase: AgentPhase::Waiting,
            native_session_id: None,
            caller_context: Some(McpCallerContext {
                credential: "forged-credential".into(),
            }),
        })
        .unwrap_err();
    assert_eq!(forged.code(), ErrorCode::OwnershipUnknown);
    assert!(!forged.is_transport_failure(), "{forged}");
    assert!(!forged.to_string().contains("forged-credential"));

    // An empty credential from the same unrelated process is also refused
    // before the Agent owner is consulted.
    let empty = client
        .request(DaemonRequest::AgentPhaseReport {
            phase: AgentPhase::Ready,
            native_session_id: None,
            caller_context: Some(McpCallerContext {
                credential: String::new(),
            }),
        })
        .unwrap_err();
    assert_eq!(empty.code(), ErrorCode::OwnershipUnknown);
}

#[test]
#[allow(clippy::too_many_lines)] // One generic-terminal product flow, asserted end to end.
fn root_ipc_fixture_login_shell_is_fenced_and_replays_exit() {
    let _serial = serial();
    let repo = fixture_repo();
    let home = short_dir("usagi-");
    let bin = home.path().join("bin");
    fs::create_dir(&bin).unwrap();
    let count = home.path().join("shell-spawn-count");
    let shell = bin.join("fixture-shell");
    write_shell(&shell, &count);
    let _daemon = start_daemon(repo.path(), home.path(), &bin, Some(&shell));
    let data_dir = channel_data_dir(home.path());
    let mut first = client(&data_dir);
    let (workspace, session, worktree) = available_scope(&mut first);

    let mut launch = |scope: TerminalLaunchScope, profile: &str| {
        first.request(DaemonRequest::Terminal {
            action: TerminalAction::Launch,
            payload: serde_json::to_value(TerminalRequest::Launch {
                intent: TerminalLaunchIntent {
                    request: TerminalLaunchRequest {
                        profile_id: TerminalProfileId::new(profile).unwrap(),
                        scope,
                    },
                    geometry: TerminalGeometry { cols: 80, rows: 24 },
                    launch_operation: None,
                },
            })
            .unwrap(),
        })
    };
    let scope = TerminalLaunchScope {
        workspace_id: workspace,
        session_id: Some(session),
        worktree_id: worktree,
    };

    let unknown = launch(scope.clone(), "untrusted-profile").unwrap_err();
    assert_eq!(unknown.code(), ErrorCode::InvalidArgument);
    assert!(!count.exists(), "unknown profile must not spawn a shell");

    let stale = launch(
        TerminalLaunchScope {
            worktree_id: WorktreeId::new(),
            ..scope
        },
        "login-shell",
    )
    .unwrap_err();
    assert_eq!(stale.code(), ErrorCode::InvalidArgument);
    assert!(!count.exists(), "stale scope must not spawn a shell");

    let DaemonReply::Ok(launched) = launch(scope, "login-shell").unwrap() else {
        panic!("generic terminal launch is synchronous");
    };
    let terminal: TerminalRef = serde_json::from_value(launched["terminal"].clone()).unwrap();
    assert_eq!(terminal.workspace_id, workspace);
    assert_eq!(terminal.session_id, Some(session));
    assert_eq!(terminal.worktree_id, worktree);
    let subscription = attach(&mut first, &terminal);
    // #519: carry this input's durable operation identity, then throw the
    // connection away as a lost acknowledgement would.
    let input_operation = OperationId::new();
    first
        .request(DaemonRequest::Terminal {
            action: TerminalAction::Input,
            payload: serde_json::to_value(TerminalRequest::Input {
                terminal: terminal.clone(),
                subscription,
                input_seq: 0,
                input_operation: Some(input_operation),
                bytes: b"go\n".to_vec(),
            })
            .unwrap(),
        })
        .unwrap();
    drop(first);

    // A fresh connection, a fresh subscription, and an epoch-local sequence back
    // at zero: only the operation identity still ties this to the earlier write.
    let mut reconnected = client(&data_dir);
    let DaemonReply::Ok(resolved) = reconnected
        .request(DaemonRequest::Terminal {
            action: TerminalAction::InputOutcome,
            payload: serde_json::to_value(TerminalRequest::InputOutcome {
                terminal: terminal.clone(),
                input_operation,
            })
            .unwrap(),
        })
        .unwrap()
    else {
        panic!("resolving an input operation is a synchronous read");
    };
    assert_eq!(resolved["outcome"], "final");
    assert_eq!(resolved["ack"], "Written");
    // An operation this daemon never recorded is a typed unknown, never a
    // fabricated success.
    let DaemonReply::Ok(unknown) = reconnected
        .request(DaemonRequest::Terminal {
            action: TerminalAction::InputOutcome,
            payload: serde_json::to_value(TerminalRequest::InputOutcome {
                terminal: terminal.clone(),
                input_operation: OperationId::new(),
            })
            .unwrap(),
        })
        .unwrap()
    else {
        panic!("resolving an input operation is a synchronous read");
    };
    assert_eq!(unknown["outcome"], "unknown");

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let DaemonReply::Ok(snapshot) = reconnected
            .request(DaemonRequest::Terminal {
                action: TerminalAction::Resync,
                payload: serde_json::to_value(TerminalRequest::Resync {
                    terminal: terminal.clone(),
                })
                .unwrap(),
            })
            .unwrap()
        else {
            unreachable!()
        };
        if snapshot["exited"] == 0 {
            let rows = restored_screen(&snapshot);
            assert!(screen_contains(&rows, "shell-ready"), "{rows:?}");
            // Exactly one echo: the operation was replayed as an answer, never
            // as a second write to the PTY.
            assert_eq!(
                rows.iter()
                    .filter(|row| row.contains("shell-input:go"))
                    .count(),
                1,
                "{rows:?}"
            );
            break;
        }
        assert!(Instant::now() < deadline, "fixture shell did not exit");
        thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(fs::read_to_string(count).unwrap().lines().count(), 1);
}

#[test]
#[allow(clippy::too_many_lines)] // One real-daemon detach/reattach/input flow.
fn drawer_close_reopen_continues_input_on_the_same_daemon_connection() {
    let _serial = serial();
    let repo = fixture_repo();
    let home = short_dir("usagi-");
    let bin = home.path().join("bin");
    fs::create_dir(&bin).unwrap();
    let shell = bin.join("fixture-shell");
    write_two_input_shell(&shell);
    let _daemon = start_daemon(repo.path(), home.path(), &bin, Some(&shell));
    let data_dir = channel_data_dir(home.path());
    let mut client = client(&data_dir);
    let (workspace, session, worktree) = available_scope(&mut client);

    let DaemonReply::Ok(launched) = client
        .request(DaemonRequest::Terminal {
            action: TerminalAction::Launch,
            payload: serde_json::to_value(TerminalRequest::Launch {
                intent: TerminalLaunchIntent {
                    request: TerminalLaunchRequest {
                        profile_id: TerminalProfileId::new("login-shell").unwrap(),
                        scope: TerminalLaunchScope {
                            workspace_id: workspace,
                            session_id: Some(session),
                            worktree_id: worktree,
                        },
                    },
                    geometry: TerminalGeometry { cols: 80, rows: 24 },
                    launch_operation: None,
                },
            })
            .unwrap(),
        })
        .expect("the fixture login shell launches")
    else {
        panic!("generic terminal launch is synchronous");
    };
    let terminal: TerminalRef = serde_json::from_value(launched["terminal"].clone()).unwrap();

    let first_attach = attach_response(&mut client, &terminal);
    assert_eq!(first_attach["next_input_seq"], 0);
    let first_subscription = first_attach["subscription"].as_u64().unwrap();
    wait_for_terminal_text(&mut client, &terminal, "shell-ready");
    client
        .request(DaemonRequest::Terminal {
            action: TerminalAction::Input,
            payload: serde_json::to_value(TerminalRequest::Input {
                terminal: terminal.clone(),
                subscription: first_subscription,
                input_seq: 0,
                input_operation: Some(OperationId::new()),
                bytes: b"first\n".to_vec(),
            })
            .unwrap(),
        })
        .expect("the first drawer input reaches the PTY");
    client
        .request(DaemonRequest::Terminal {
            action: TerminalAction::Detach,
            payload: serde_json::to_value(TerminalRequest::Detach {
                terminal: terminal.clone(),
                subscription: first_subscription,
            })
            .unwrap(),
        })
        .expect("closing the drawer detaches only its subscription");

    let second_attach = attach_response(&mut client, &terminal);
    assert_eq!(second_attach["next_input_seq"], 1);
    let second_subscription = second_attach["subscription"].as_u64().unwrap();
    client
        .request(DaemonRequest::Terminal {
            action: TerminalAction::Input,
            payload: serde_json::to_value(TerminalRequest::Input {
                terminal: terminal.clone(),
                subscription: second_subscription,
                input_seq: 1,
                input_operation: Some(OperationId::new()),
                bytes: b"second\n".to_vec(),
            })
            .unwrap(),
        })
        .expect("the reopened drawer continues at the daemon ledger cursor");

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let DaemonReply::Ok(snapshot) = client
            .request(DaemonRequest::Terminal {
                action: TerminalAction::Resync,
                payload: serde_json::to_value(TerminalRequest::Resync {
                    terminal: terminal.clone(),
                })
                .unwrap(),
            })
            .expect("the terminal remains readable")
        else {
            unreachable!()
        };
        let rows = restored_screen(&snapshot);
        if screen_contains(&rows, "shell-input:first")
            && screen_contains(&rows, "shell-input:second")
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "both drawer inputs never reached the PTY: {rows:?}"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

/// Wait until the fixture provider has recorded `expected` spawns. The fixture
/// appends one line per child, so this is the observable spawn count without
/// depending on a fixed sleep.
fn wait_for_spawns(count: &Path, expected: usize) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let observed = fs::read_to_string(count).map_or_default(|body| body.lines().count());
        assert!(
            observed <= expected,
            "the fixture spawned more children than the {expected} expected"
        );
        if observed == expected {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "the fixture provider did not reach {expected} spawns"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

fn assert_private_agy_workspace(
    arguments: &[String],
    data_dir: &Path,
    repo: &Path,
    home: &Path,
) -> PathBuf {
    let add_dir = arguments
        .iter()
        .position(|argument| argument == "--add-dir")
        .and_then(|position| arguments.get(position + 1))
        .map(PathBuf::from)
        .expect("managed AGY launch carries its private configuration workspace");
    // AGY runs commands in the first workspace in path order, so the launch
    // adds the integration through an alias that sorts after the worktree.
    assert_eq!(
        add_dir
            .parent()
            .map(|parent| parent.canonicalize().unwrap()),
        Some(repo.canonicalize().unwrap().join(".usagi")),
        "managed plugin workspace {} must be the workspace alias",
        add_dir.display()
    );
    assert!(
        add_dir
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("workspace-agy-")
    );
    let integration = fs::read_link(&add_dir).expect("the alias is a symlink");
    assert!(
        integration.starts_with(data_dir.canonicalize().unwrap().join("agent-integrations")),
        "managed plugin workspace {} escaped daemon data {}",
        integration.display(),
        data_dir.display()
    );
    let plugin = add_dir.join(".agents");
    for document in ["mcp_config.json", "hooks.json"] {
        assert!(plugin.join(document).is_file());
    }
    assert!(!repo.join(".agents/plugins/usagi-runtime").exists());
    assert!(!home.join(".gemini/config").exists());
    add_dir
}

fn assert_agy_conversation_state(state: &Path) {
    assert!(state.join("conversations").is_dir());
    assert!(state.join("brain").is_dir());
    assert!(state.join("bin/agentapi").is_file());
    for database in [
        "conversation_summaries.db",
        "conversation_summaries.db-shm",
        "conversation_summaries.db-wal",
    ] {
        assert!(state.join(database).is_file());
    }
    assert_eq!(
        fs::read_to_string(state.join("settings.json")).unwrap(),
        "{\"existing\":true}\n"
    );
    assert!(!state.join("plugins").exists());
    assert!(!state.join("import_manifest.json").exists());
}

/// Shipping composition E2E for the AGY-specific chain: private workspace
/// configuration discovery, structured hook capture, cold interruption, and exact
/// provider-native resume without a replacement prompt.
#[test]
fn agy_private_workspace_captures_and_exactly_resumes_one_conversation() {
    let _serial = serial();
    exercise_agy_exact_resume(None);
}

#[test]
fn agy_private_workspace_captures_and_headlessly_resumes_one_conversation() {
    let _serial = serial();
    exercise_agy_exact_resume(Some("--version\n次の opaque turn"));
}

#[allow(clippy::too_many_lines)] // Both interaction modes share cold-restart, context, exact-target, and no-double-spawn assertions.
fn exercise_agy_exact_resume(headless_prompt: Option<&str>) {
    let repo = fixture_repo();
    fs::create_dir(repo.path().join(".usagi")).unwrap();
    fs::write(
        repo.path().join(".usagi/config.toml"),
        "[agents.agy]\nmodels = [\"fixture-agy\"]\n",
    )
    .unwrap();
    git(repo.path(), &["add", ".usagi/config.toml"]);
    git(repo.path(), &["commit", "-qm", "fixture agy config"]);

    let home = short_dir("usagi-agy-");
    let bin = home.path().join("bin");
    let count = home.path().join("agy-spawn-count");
    let argv = home.path().join("agy-argv");
    write_restartable_agy(&bin, &count, &argv);
    let state = home.path().join(".gemini/antigravity-cli");
    fs::create_dir_all(&state).unwrap();
    fs::write(state.join("settings.json"), "{\"existing\":true}\n").unwrap();
    let daemon = start_daemon_with_sandbox_home(repo.path(), home.path(), &bin);
    let data_dir = channel_data_dir(home.path());
    let mut first = client(&data_dir);
    let (workspace, session, _) = available_scope(&mut first);
    let (_, terminal) = launch(&mut first, workspace, session, Some("agy"));
    wait_for_terminal_text(&mut first, &terminal, "agy-ready");
    wait_for_spawns(&count, 1);

    let initial = nul_arguments(&argv);
    let add_dir = assert_private_agy_workspace(&initial, &data_dir, repo.path(), home.path());
    assert_agy_conversation_state(&state);
    drop(first);
    drop(daemon);
    let _restarted = spawn_daemon_command(
        repo.path(),
        home.path(),
        &bin,
        None,
        None,
        Some(home.path()),
    );
    let mut second = client(&data_dir);
    let (operation, replacement, target) =
        resume_mode(&mut second, workspace, session, headless_prompt);
    assert_eq!(
        target.adapter_revision,
        usagi_daemon::usecase::agy::PROFILE_REVISION
    );
    assert!(
        !serde_json::to_string(&target)
            .unwrap()
            .contains("fixture-agy-conversation")
    );
    wait_for_spawns(&count, 2);
    wait_for_terminal_text(&mut second, &replacement, "agy-ready");

    let resumed = nul_arguments(&argv);
    assert_eq!(
        resumed
            .iter()
            .filter(|argument| argument.as_str() == "fixture-agy-conversation")
            .count(),
        1
    );
    assert!(
        resumed
            .windows(2)
            .any(|arguments| { arguments == ["--conversation", "fixture-agy-conversation"] })
    );
    assert!(resumed.windows(2).any(|arguments| {
        arguments[0] == "--add-dir" && arguments[1] == add_dir.to_string_lossy()
    }));
    let context: serde_json::Value =
        serde_json::from_slice(&fs::read(argv.with_extension("context")).unwrap()).unwrap();
    assert!(
        context["injectSteps"][0]["ephemeralMessage"]
            .as_str()
            .is_some_and(|prompt| !prompt.is_empty())
    );
    if let Some(prompt) = headless_prompt {
        assert!(
            resumed
                .windows(2)
                .any(|arguments| arguments == ["--print", prompt])
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let request = DaemonRequest::ResumeAgentHeadless {
                operation_id: operation.clone(),
                target: target.clone(),
                prompt: prompt.to_owned(),
                caller_context: None,
            };
            let reply = second
                .request(request)
                .expect("headless replay remains available");
            let body = match reply {
                DaemonReply::Accepted { body, .. } | DaemonReply::Ok(body) => body,
            };
            if body["completed"] == true {
                break;
            }
            assert!(Instant::now() < deadline, "headless AGY did not complete");
            thread::sleep(Duration::from_millis(20));
        }
        let reply = second
            .request(DaemonRequest::AgentInventory {
                workspace,
                caller_context: None,
            })
            .unwrap();
        let body = match reply {
            DaemonReply::Accepted { body, .. } | DaemonReply::Ok(body) => body,
        };
        let inventory: usagi_core::domain::agent::AgentInventory =
            serde_json::from_value(body).unwrap();
        assert!(inventory.resumable.iter().any(|item| {
            item.available
                && item.target.as_ref().is_some_and(|next| {
                    next.runtime_id != target.runtime_id && next.continuation == target.continuation
                })
        }));
        assert_eq!(fs::read_to_string(count).unwrap().lines().count(), 2);
    } else {
        assert!(
            resumed
                .iter()
                .all(|argument| !matches!(argument.as_str(), "--prompt-interactive" | "--print"))
        );
    }
}

/// #510 product E2E: after a cold restart every interrupted conversation becomes
/// its own tab, and only an explicit per-tab resume starts a provider.
///
/// The daemon is `SIGKILL`ed (not stopped) so the old PTYs are genuinely gone,
/// then a fresh daemon is started against the same home. Fresh start, inventory,
/// and the TUI projection must invoke zero provider resumes; the one explicit
/// action must produce exactly one operation, one child spawn, and one new
/// `TerminalRef` for exactly the selected lineage.
#[test]
#[allow(clippy::too_many_lines)] // One cold-restart product flow, asserted end to end.
fn root_ipc_cold_restart_projects_interrupted_history_and_resumes_one_exact_tab() {
    use std::collections::BTreeSet;
    use usagi_core::domain::agent::{
        AgentInventory, AgentResumeRelation, AgentRuntimeInventoryState,
    };
    use usagi_tui::usecase::application::interrupted_tab::{
        accept_replacement, project, resume_command,
    };

    let _serial = serial();
    let repo = fixture_repo();
    let home = short_dir("usagi-");
    let bin = home.path().join("bin");
    let count = home.path().join("spawn-count");
    write_codex(&bin, &count, 0);
    let data_dir = channel_data_dir(home.path());

    // One managed-session Agent and one workspace-root Agent, so the restart
    // leaves two distinct conversation lineages in two distinct scopes.
    let daemon = start_daemon(repo.path(), home.path(), &bin, None);
    let mut first = client(&data_dir);
    let (workspace, session, _) = available_scope(&mut first);
    let (session_operation, session_terminal) = launch(&mut first, workspace, session, None);
    let root_operation = OperationId::new().to_string();
    let root_intent = AgentLaunchIntent {
        workspace,
        session: None,
        profile: None,
        model: None,
    };
    let root_reply = first
        .request(DaemonRequest::Agent {
            operation_id: root_operation.clone(),
            intent: root_intent.clone(),
        })
        .expect("workspace-root fixture Codex is admitted");
    let DaemonReply::Accepted { body, .. } = root_reply else {
        panic!("root launch must be admitted as an operation");
    };
    // Two concurrent scopes: each admission names its own operation and its own
    // intent, so neither client can correlate the other's answer (#522).
    assert_ne!(root_operation, session_operation);
    assert_agent_identity(&body, &root_operation, &root_intent);
    assert_ne!(
        body["semantic_digest"],
        serde_json::Value::String(expected_digest(&launch_intent(workspace, session, None)))
    );
    let root_terminal: TerminalRef = serde_json::from_value(body["terminal"].clone()).unwrap();
    assert_eq!(root_terminal.session_id, None);
    // Both fixture children are running before the cold failure.
    wait_for_spawns(&count, 2);
    let spawns_before_restart = 2;

    // A cold failure: SIGKILL, not a `daemon stop` that retires live resources.
    drop(first);
    drop(daemon);
    let _restarted = spawn_daemon(repo.path(), home.path(), &bin, None);
    let mut client = client(&data_dir);

    let inventory = |client: &mut IpcClient<std::os::unix::net::UnixStream>| -> AgentInventory {
        let reply = client
            .request(DaemonRequest::AgentInventory {
                workspace,
                caller_context: None,
            })
            .expect("Agent inventory is available after a cold restart");
        let body = match reply {
            DaemonReply::Accepted { body, .. } | DaemonReply::Ok(body) => body,
        };
        serde_json::from_value(body).expect("inventory decodes into the shared projection")
    };
    let observed = inventory(&mut client);
    assert_eq!(observed.workspace_id, workspace);
    // No old PTY was restored as live.
    assert!(
        observed
            .runtimes
            .iter()
            .all(|item| item.state != AgentRuntimeInventoryState::Live),
        "{observed:?}"
    );

    // The shipping TUI reducer projects the inventory. Nothing here resumes.
    let allowed = BTreeSet::from([session]);
    let projection = project(
        &observed,
        workspace,
        &allowed,
        &[],
        &BTreeSet::new(),
        &BTreeSet::new(),
    );
    assert_eq!(projection.tabs.len(), 2, "{projection:?}");
    // Root and managed-session histories are separate, stable tabs.
    assert!(
        projection
            .tabs
            .iter()
            .any(|tab| tab.session_id.is_none() && tab.last_terminal.fences(&root_terminal))
    );
    assert!(
        projection
            .tabs
            .iter()
            .any(|tab| tab.session_id == Some(session)
                && tab.last_terminal.fences(&session_terminal))
    );
    // A repeated observation converges to the same tabs instead of duplicating.
    let again = project(
        &inventory(&mut client),
        workspace,
        &allowed,
        &[],
        &BTreeSet::new(),
        &BTreeSet::new(),
    );
    assert_eq!(again.tabs, projection.tabs);
    assert_eq!(
        fs::read_to_string(&count).unwrap().lines().count(),
        spawns_before_restart,
        "fresh start, inventory, and projection must not invoke a provider resume"
    );

    // One explicit resume of the root tab, carrying only the daemon's own opaque
    // target plus a fresh operation.
    let selected = projection
        .tabs
        .iter()
        .find(|tab| tab.session_id.is_none())
        .expect("the root history is projected");
    let other = projection
        .tabs
        .iter()
        .find(|tab| tab.session_id == Some(session))
        .expect("the managed-session history is projected");
    assert!(selected.resumable(), "{selected:?}");
    let command = resume_command(selected, None, OperationId::new()).expect("the tab is resumable");
    let request = DaemonRequest::ResumeAgent {
        operation_id: command.operation.to_string(),
        target: command.target.clone(),
        caller_context: None,
    };
    let DaemonReply::Accepted { body, .. } = client
        .request(request)
        .expect("the exact target resumes through root IPC")
    else {
        panic!("an exact resume must be admitted as a daemon operation");
    };
    let replacement: TerminalRef = serde_json::from_value(body["terminal"].clone()).unwrap();
    let relation: AgentResumeRelation =
        serde_json::from_value(body["resume_relation"].clone()).expect("the relation is returned");
    let continuation = serde_json::from_value(body["continuation"].clone()).unwrap();
    // The TUI accepts the replacement only because every fence agrees.
    let accepted = accept_replacement(
        selected,
        command.operation,
        command.operation,
        continuation,
        Some(&relation),
        &replacement,
    )
    .expect("the daemon answer satisfies every resume fence");
    assert_eq!(accepted.continuation, selected.continuation);
    assert!(!replacement.fences(&root_terminal));
    assert_eq!(replacement.session_id, None);

    // A replayed click resolves to the same operation without a second spawn.
    let replayed = client
        .request(DaemonRequest::ResumeAgent {
            operation_id: command.operation.to_string(),
            target: command.target,
            caller_context: None,
        })
        .expect("a replayed exact resume is idempotent");
    let replayed_terminal: TerminalRef = match replayed {
        DaemonReply::Accepted { body, .. } | DaemonReply::Ok(body) => {
            serde_json::from_value(body["terminal"].clone()).unwrap()
        }
    };
    assert_eq!(replayed_terminal, replacement);
    // One explicit resume spawns exactly one replacement child, and the replay
    // never adds a second one.
    wait_for_spawns(&count, spawns_before_restart + 1);

    // The other lineage is untouched: still interrupted, still resumable, and
    // never replaced by this operation.
    let after = project(
        &inventory(&mut client),
        workspace,
        &allowed,
        &[],
        &BTreeSet::new(),
        &BTreeSet::new(),
    );
    let untouched = after
        .tabs
        .iter()
        .find(|tab| tab.continuation == other.continuation)
        .expect("the unselected history keeps its own tab");
    assert_eq!(untouched.last_terminal, other.last_terminal);
    assert!(untouched.resumable());
    // The resumed lineage converged onto its live replacement, so it no longer
    // projects an interrupted tab.
    assert!(
        after
            .tabs
            .iter()
            .all(|tab| tab.continuation != selected.continuation),
        "{after:?}"
    );
}

/// #574 product E2E: a shipping restart hands authority to a second daemon
/// process without replacing either real generic PTY child.
///
/// The old client stays connected while a second client closes and reopens
/// directly against the daemon-written owner endpoint. This pins both routing
/// modes across the locator switch: control moves to the new active generation,
/// while terminal traffic continues to reach the draining owner. The fixture
/// children exit only after input reaches those exact PTYs; a concurrent launch
/// on the successor then proves that the old owner's capacity was released.
#[test]
#[allow(clippy::too_many_lines)] // One two-process rollover contract, asserted end to end.
fn root_restart_rolls_over_two_real_generic_ptys_without_a_readiness_retry() {
    let _serial = serial();
    let repo = fixture_repo();
    let home = short_dir("usagi-");
    let bin = home.path().join("bin");
    let shell_spawns = home.path().join("shell-spawn-count");
    fs::create_dir_all(&bin).unwrap();
    let shell = bin.join("fixture-shell");
    write_shell(&shell, &shell_spawns);

    let old_daemon = start_daemon(repo.path(), home.path(), &bin, Some(&shell));
    let data_dir = channel_data_dir(home.path());
    let mut persistent = client(&data_dir);
    let (workspace, session, worktree) = available_scope(&mut persistent);
    let launch_shell = |client: &mut IpcClient<std::os::unix::net::UnixStream>| {
        let DaemonReply::Ok(launched) = client
            .request(DaemonRequest::Terminal {
                action: TerminalAction::Launch,
                payload: serde_json::to_value(TerminalRequest::Launch {
                    intent: TerminalLaunchIntent {
                        request: TerminalLaunchRequest {
                            profile_id: TerminalProfileId::new("login-shell").unwrap(),
                            scope: TerminalLaunchScope {
                                workspace_id: workspace,
                                session_id: Some(session),
                                worktree_id: worktree,
                            },
                        },
                        geometry: TerminalGeometry { cols: 80, rows: 24 },
                        launch_operation: None,
                    },
                })
                .unwrap(),
            })
            .expect("the generic PTY launches before rollover")
        else {
            panic!("generic terminal launch is synchronous");
        };
        serde_json::from_value::<TerminalRef>(launched["terminal"].clone()).unwrap()
    };
    let persistent_terminal = launch_shell(&mut persistent);
    let reopened_terminal = launch_shell(&mut persistent);
    assert_eq!(
        reopened_terminal.daemon_generation,
        persistent_terminal.daemon_generation
    );
    wait_for_spawns(&shell_spawns, 2);
    let persistent_subscription = attach(&mut persistent, &persistent_terminal);

    let old_generation = persistent_terminal.daemon_generation;
    let before = live_process_identities(&data_dir);
    assert_eq!(before.len(), 2, "both generic PTYs are live");
    let old_pid = daemon_pid(&data_dir);
    let old_registry = read_registry_document(&data_dir)
        .unwrap()
        .expect("the active generation is registered");
    let old_entry = old_registry
        .generations
        .iter()
        .find(|entry| entry.generation == old_generation)
        .expect("the terminal owner is registered");
    assert_eq!(u64::from(old_entry.process.pid), old_pid);

    // Lifecycle is machine-wide: both standby hydration and the rollover
    // control request must stay independent of an unrelated caller cwd.
    let restart_cwd = short_dir("restart-cwd-");
    let mut restart = usagi_command(
        home.path(),
        Channel::Local,
        restart_cwd.path(),
        &["daemon".as_ref(), "restart".as_ref()],
    );
    let restarted = restart.output().expect("the shipping restart command runs");
    assert!(
        restarted.status.success(),
        "{}{}",
        String::from_utf8_lossy(&restarted.stdout),
        String::from_utf8_lossy(&restarted.stderr)
    );

    // No retry or post-command polling is allowed here: success means the
    // successor is already published, accepting handshakes, and serving a
    // complete control request when restart.output() returns.
    let document = read_registry_document(&data_dir)
        .unwrap()
        .expect("rollover keeps a registry");
    let active = document
        .current
        .and_then(|current| {
            document
                .generations
                .iter()
                .find(|entry| entry.generation == current)
        })
        .expect("restart returns with an active generation");
    assert!(document.generations.iter().any(|entry| {
        entry.generation == old_generation
            && entry.role == usagi_daemon::usecase::generation::GenerationRole::Draining
    }));
    assert_ne!(active.process.pid, old_entry.process.pid);
    let new_pid = u64::from(active.process.pid);
    let new_generation = active.generation;
    assert_eq!(
        read_locator(&data_dir.join("daemon"))
            .expect("restart returns with a published locator")
            .generation
            .0,
        new_generation.as_str()
    );
    let stream = connect_current(&data_dir)
        .expect("restart returns with a successor that accepts a connection");
    let auth =
        usagi_daemon::infrastructure::unix_transport::read_current_client_auth_token(&data_dir);
    let mut successor = IpcClient::connect_with_auth(
        stream,
        client_incarnation().to_owned(),
        OperationId::new().to_string(),
        ClientPolicy::cli(),
        shipping_build_identity(),
        daemon_fixture::client_workspace(&data_dir),
        auth.as_deref(),
    )
    .expect("restart returns with a successor that completes the first handshake");
    successor
        .request(DaemonRequest::Tenant {
            action: usagi_core::infrastructure::ipc::TenantAction::Inventory,
            root: None,
            force: false,
        })
        .expect("restart returns with a successor that serves the first request");
    assert_ne!(new_pid, old_pid);
    assert_ne!(new_generation, old_generation);
    assert!(alive(old_pid), "the PTY owner must remain draining");
    assert_eq!(
        live_process_identities(&data_dir),
        before,
        "rollover must preserve both child process identities"
    );
    assert_eq!(
        fs::read_to_string(&shell_spawns).unwrap().lines().count(),
        2
    );

    let refused = persistent
        .request(DaemonRequest::Session {
            action: SessionAction::Remove,
            operation_id: OperationId::new().to_string(),
            payload: serde_json::json!({"name": "missing"}),
        })
        .expect_err("a persistent old connection loses control authority");
    assert_eq!(refused.code(), ErrorCode::GenerationRolledOver);

    // Simulate a TUI lane closing and reopening after current.json changed. The
    // endpoint comes only from the daemon-written trusted directory.
    let directory = TrustedGenerationDirectory::new(&data_dir);
    let endpoints = directory.snapshot().unwrap();
    let old_endpoint = endpoints
        .owner(old_generation)
        .expect("the draining owner remains addressable");
    let stream = connect_generation(&data_dir, old_endpoint)
        .expect("the TUI can reconnect to the draining endpoint");
    let old_auth = usagi_daemon::infrastructure::unix_transport::read_generation_client_auth_token(
        &data_dir,
        &old_endpoint.generation.as_str(),
    );
    let mut reopened = IpcClient::connect_with_auth(
        stream,
        client_incarnation().to_owned(),
        OperationId::new().to_string(),
        ClientPolicy::tui(),
        shipping_build_identity(),
        daemon_fixture::client_workspace(&data_dir),
        old_auth.as_deref(),
    )
    .expect("the draining owner completes an ordinary handshake");
    let reopened_subscription = attach(&mut reopened, &reopened_terminal);

    persistent
        .request(DaemonRequest::Terminal {
            action: TerminalAction::Input,
            payload: serde_json::to_value(TerminalRequest::Input {
                terminal: persistent_terminal,
                subscription: persistent_subscription,
                input_seq: 0,
                input_operation: Some(OperationId::new()),
                bytes: b"finish-first\n".to_vec(),
            })
            .unwrap(),
        })
        .expect("the persistent lane still reaches its old generic PTY");
    reopened
        .request(DaemonRequest::Terminal {
            action: TerminalAction::Input,
            payload: serde_json::to_value(TerminalRequest::Input {
                terminal: reopened_terminal,
                subscription: reopened_subscription,
                input_seq: 0,
                input_operation: Some(OperationId::new()),
                bytes: b"finish-second\n".to_vec(),
            })
            .unwrap(),
        })
        .expect("the reopened lane reaches the old generic PTY");
    drop(reopened);
    drop(persistent);

    // Race G1's two exits with a G2 spawn. The global allocator must release the
    // old claims without waiting for the old generation's retained tombstones
    // to age out.
    let successor_intent = TerminalLaunchIntent {
        request: TerminalLaunchRequest {
            profile_id: TerminalProfileId::new("login-shell").unwrap(),
            scope: TerminalLaunchScope {
                workspace_id: workspace,
                session_id: Some(session),
                worktree_id: worktree,
            },
        },
        geometry: TerminalGeometry { cols: 80, rows: 24 },
        launch_operation: Some(OperationId::new()),
    };
    let successor_launch = match successor
        .request(DaemonRequest::Terminal {
            action: TerminalAction::Launch,
            payload: serde_json::to_value(TerminalRequest::Launch {
                intent: successor_intent,
            })
            .unwrap(),
        })
        .expect("the first successor control request is admitted after restart")
    {
        DaemonReply::Ok(body) => body,
        other @ DaemonReply::Accepted { .. } => {
            panic!("successor generic terminal launch is synchronous: {other:?}")
        }
    };
    let successor_terminal: TerminalRef =
        serde_json::from_value(successor_launch["terminal"].clone()).unwrap();
    assert_eq!(successor_terminal.daemon_generation, new_generation);
    let deadline = Instant::now() + Duration::from_secs(5);
    let successor_child = loop {
        if let Some(identity) = durable_records(&data_dir).into_iter().find_map(|record| {
            let terminal: TerminalRef = serde_json::from_value(record["terminal"].clone()).ok()?;
            (terminal == successor_terminal && record["state"] == "running").then(|| {
                (
                    record["process"]["pid"].as_u64().unwrap(),
                    record["process"]["start_identity"]
                        .as_str()
                        .unwrap()
                        .to_owned(),
                )
            })
        }) {
            break identity;
        }
        assert!(
            Instant::now() < deadline,
            "successor PTY did not publish a live process identity"
        );
        thread::sleep(Duration::from_millis(20));
    };
    assert!(
        !before.contains(&successor_child),
        "G2 must spawn a new child rather than adopt either G1 child"
    );
    assert_eq!(
        fs::read_to_string(&shell_spawns).unwrap().lines().count(),
        2,
        "rollover must not respawn the old generic child"
    );

    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        if before.iter().all(|(pid, _)| !alive(*pid)) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "an old generic PTY child did not exit"
        );
        thread::sleep(Duration::from_millis(20));
    }
    assert!(
        alive(new_pid),
        "the successor remains active after collection"
    );
    assert_eq!(
        fs::read_to_string(&shell_spawns).unwrap().lines().count(),
        2
    );

    // The replacement is not this test's direct Child, so reap it through the
    // fixture's exact lifecycle-record path before the temporary home vanishes.
    daemon_fixture::reap(home.path());
    drop(old_daemon);
}

/// Managed self-update uses the same seamless handoff as restart, but a
/// retained generic PTY is a successful result rather than a repair failure.
/// The hidden build override is debug-only and lets one shipping fixture
/// process advertise the previous artifact without compiling a second binary.
#[test]
#[allow(clippy::too_many_lines)] // One real owner/handoff/PTY continuity contract.
fn managed_update_with_a_live_generic_pty_keeps_the_draining_owner() {
    let _serial = serial();
    let repo = fixture_repo();
    let home = short_dir("usagi-");
    let bin = home.path().join("bin");
    let shell_spawns = home.path().join("shell-spawn-count");
    fs::create_dir_all(&bin).unwrap();
    let shell = bin.join("fixture-shell");
    write_shell(&shell, &shell_spawns);

    let mut old_daemon =
        start_daemon_with_source_identity(repo.path(), home.path(), &bin, &shell, &"a".repeat(64));
    let data_dir = channel_data_dir(home.path());
    let mut persistent = client(&data_dir);
    let (workspace, session, worktree) = available_scope(&mut persistent);
    let DaemonReply::Ok(launched) = persistent
        .request(DaemonRequest::Terminal {
            action: TerminalAction::Launch,
            payload: serde_json::to_value(TerminalRequest::Launch {
                intent: TerminalLaunchIntent {
                    request: TerminalLaunchRequest {
                        profile_id: TerminalProfileId::new("login-shell").unwrap(),
                        scope: TerminalLaunchScope {
                            workspace_id: workspace,
                            session_id: Some(session),
                            worktree_id: worktree,
                        },
                    },
                    geometry: TerminalGeometry { cols: 80, rows: 24 },
                    launch_operation: None,
                },
            })
            .unwrap(),
        })
        .expect("the generic PTY launches before managed synchronization")
    else {
        panic!("generic terminal launch is synchronous");
    };
    let terminal: TerminalRef = serde_json::from_value(launched["terminal"].clone()).unwrap();
    let subscription = attach(&mut persistent, &terminal);
    wait_for_spawns(&shell_spawns, 1);
    let children_before = live_process_identities(&data_dir);
    let old_pid = daemon_pid(&data_dir);
    let old_generation = terminal.daemon_generation;

    let sync_cwd = short_dir("managed-update-cwd-");
    let synchronized = usagi_command(
        home.path(),
        Channel::Local,
        sync_cwd.path(),
        &["daemon".as_ref(), "sync-after-update".as_ref()],
    )
    .output()
    .expect("managed daemon synchronization runs");
    assert!(
        synchronized.status.success(),
        "{}{}",
        String::from_utf8_lossy(&synchronized.stdout),
        String::from_utf8_lossy(&synchronized.stderr)
    );
    assert!(
        String::from_utf8_lossy(&synchronized.stdout)
            .contains("installed build is current and serving")
    );

    let document = read_registry_document(&data_dir)
        .unwrap()
        .expect("managed update keeps a generation registry");
    let current = document.current.expect("a successor is current");
    assert_ne!(current, old_generation);
    assert!(document.generations.iter().any(|entry| {
        entry.generation == old_generation
            && entry.role == usagi_daemon::usecase::generation::GenerationRole::Draining
    }));
    assert!(alive(old_pid), "the generic PTY owner remains draining");
    assert_eq!(live_process_identities(&data_dir), children_before);

    let stream = connect_current(&data_dir).expect("the managed successor accepts immediately");
    let successor = IpcClient::connect(
        stream,
        client_incarnation().to_owned(),
        OperationId::new().to_string(),
        ClientPolicy::cli(),
        shipping_build_identity(),
        daemon_fixture::client_workspace(&data_dir),
    )
    .expect("the managed successor serves the current build");
    assert_eq!(successor.server_build(), &shipping_build_identity());

    persistent
        .request(DaemonRequest::Terminal {
            action: TerminalAction::Input,
            payload: serde_json::to_value(TerminalRequest::Input {
                terminal,
                subscription,
                input_seq: 0,
                input_operation: Some(OperationId::new()),
                bytes: b"finish-managed\n".to_vec(),
            })
            .unwrap(),
        })
        .expect("the draining owner still serves its generic PTY");
    drop(successor);
    drop(persistent);
    daemon_fixture::reap(home.path());
    let _ = old_daemon.terminate_and_wait(Duration::from_secs(2));
}

#[test]
fn managed_update_sync_never_cold_starts_an_absent_or_crashed_daemon() {
    let _serial = serial();
    let repo = fixture_repo();
    let home = short_dir("usagi-");
    let sync = usagi_command(
        home.path(),
        Channel::Local,
        repo.path(),
        &["daemon".as_ref(), "sync-after-update".as_ref()],
    )
    .output()
    .expect("managed synchronization observes an absent daemon");
    assert!(sync.status.success());
    assert!(
        String::from_utf8_lossy(&sync.stdout).contains("daemon is not running; left it stopped")
    );
    assert!(
        !channel_data_dir(home.path())
            .join("daemon/current.json")
            .exists()
    );

    let crashed_home = short_dir("usagi-");
    let bin = crashed_home.path().join("bin");
    fs::create_dir_all(&bin).unwrap();
    let mut crashed = start_daemon(repo.path(), crashed_home.path(), &bin, None);
    let crashed_data = channel_data_dir(crashed_home.path());
    drop(client(&crashed_data));
    crashed.child.kill().unwrap();
    crashed.child.wait().unwrap();
    assert!(
        crashed_data.join("daemon/current.json").exists(),
        "SIGKILL leaves a stale published locator"
    );

    let recovered = usagi_command(
        crashed_home.path(),
        Channel::Local,
        repo.path(),
        &["daemon".as_ref(), "sync-after-update".as_ref()],
    )
    .output()
    .expect("managed synchronization recovers the crashed owner");
    assert!(
        recovered.status.success(),
        "{}{}",
        String::from_utf8_lossy(&recovered.stdout),
        String::from_utf8_lossy(&recovered.stderr)
    );
    assert!(
        String::from_utf8_lossy(&recovered.stdout)
            .contains("daemon is not running; left it stopped")
    );
    assert!(!crashed_data.join("daemon/current.json").exists());
    assert!(!crashed_data.join("daemon/daemon.json").exists());
}

/// A successor hydrates only its startup workspace. While the predecessor
/// keeps a generic PTY, its other workspace fences cannot move to that
/// successor, so managed update must leave the whole owner active.
#[test]
#[allow(clippy::too_many_lines)] // One real multi-workspace update and PTY continuity contract.
fn managed_update_preserves_multiple_workspace_connections_when_a_terminal_is_live() {
    let _serial = serial();
    let first = fixture_repo();
    let second = fixture_repo();
    let home = short_dir("usagi-");
    let bin = home.path().join("bin");
    fs::create_dir_all(&bin).unwrap();
    fs::copy(env!("CARGO_BIN_EXE_usagi"), bin.join("usagi")).unwrap();
    let shell = bin.join("fixture-shell");
    let shell_spawns = home.path().join("shell-spawn-count");
    write_shell(&shell, &shell_spawns);
    let mut old_daemon =
        start_daemon_with_source_identity(first.path(), home.path(), &bin, &shell, &"a".repeat(64));
    let data_dir = channel_data_dir(home.path());
    let mut first_client = client(&data_dir);
    let (workspace, session, worktree) = available_scope(&mut first_client);
    let selected_second = usagi_core::infrastructure::ipc::ClientWorkspace::Selected {
        root: usagi_core::infrastructure::paths::wire_workspace_root(
            fs::canonicalize(second.path()).unwrap(),
        ),
    };
    let auth =
        usagi_daemon::infrastructure::unix_transport::read_current_client_auth_token(&data_dir);
    let mut second_client = IpcClient::connect_with_auth(
        connect_current(&data_dir).unwrap(),
        client_incarnation().to_owned(),
        OperationId::new().to_string(),
        ClientPolicy::cli(),
        shipping_build_identity(),
        selected_second.clone(),
        auth.as_deref(),
    )
    .expect("the same owner adopts the second workspace");
    let second_scope = available_scope(&mut second_client);
    assert_ne!(workspace, second_scope.0);
    let DaemonReply::Ok(launched) = first_client
        .request(DaemonRequest::Terminal {
            action: TerminalAction::Launch,
            payload: serde_json::to_value(TerminalRequest::Launch {
                intent: TerminalLaunchIntent {
                    request: TerminalLaunchRequest {
                        profile_id: TerminalProfileId::new("login-shell").unwrap(),
                        scope: TerminalLaunchScope {
                            workspace_id: workspace,
                            session_id: Some(session),
                            worktree_id: worktree,
                        },
                    },
                    geometry: TerminalGeometry { cols: 80, rows: 24 },
                    launch_operation: None,
                },
            })
            .unwrap(),
        })
        .unwrap()
    else {
        panic!("generic terminal launch is synchronous");
    };
    let terminal: TerminalRef = serde_json::from_value(launched["terminal"].clone()).unwrap();
    let subscription = attach(&mut first_client, &terminal);
    wait_for_spawns(&shell_spawns, 1);
    let children_before = live_process_identities(&data_dir);
    let old_pid = daemon_pid(&data_dir);
    let registry_before = read_registry_document(&data_dir).unwrap().unwrap();
    let sync_cwd = short_dir("managed-update-cwd-");
    let synchronized = usagi_command(
        home.path(),
        Channel::Local,
        sync_cwd.path(),
        &["daemon".as_ref(), "sync-after-update".as_ref()],
    )
    .env("USAGI_UPDATE_SYNC_OUTCOMES", "1")
    .env("USAGI_MANAGED_UPDATE", "1")
    .env("USAGI_UPDATE_AUTO_SYNC", "1")
    .output()
    .unwrap();
    let output = String::from_utf8_lossy(&synchronized.stdout);
    assert_eq!(
        synchronized.status.code(),
        Some(4),
        "{output}{}",
        String::from_utf8_lossy(&synchronized.stderr)
    );
    assert!(
        output.contains("deferred to preserve 2 workspace connection(s)"),
        "{output}"
    );
    assert!(!output.contains("installed build is current and serving"));
    assert_eq!(daemon_pid(&data_dir), old_pid);
    assert_eq!(
        read_registry_document(&data_dir).unwrap().unwrap(),
        registry_before,
        "deferral must not create a standby or commit a handoff"
    );
    assert_eq!(live_process_identities(&data_dir), children_before);

    let worker_deadline = Instant::now() + DAEMON_READINESS_TIMEOUT;
    let worker_pid = loop {
        if let Some(pid) = fs::read_to_string(data_dir.join("daemon/pending-update-worker.lock"))
            .ok()
            .and_then(|text| text.trim().parse::<u64>().ok())
        {
            break pid;
        }
        assert!(
            Instant::now() < worker_deadline,
            "queued update worker did not start"
        );
        thread::sleep(Duration::from_millis(20));
    };
    let duplicate = usagi_command(
        home.path(),
        Channel::Local,
        sync_cwd.path(),
        &["daemon".as_ref(), "continue-update".as_ref()],
    )
    .output()
    .unwrap();
    assert!(duplicate.status.success(), "duplicate workers coalesce");
    // Observe an actual deferred retry before allowing the PTY to exit. A
    // worker PID alone does not distinguish startup from a completed attempt.
    loop {
        let attempted = fs::read(data_dir.join("daemon/pending-update.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
            .is_some_and(|request| request["attempts"].as_u64().is_some_and(|count| count > 0));
        if attempted {
            break;
        }
        assert!(
            Instant::now() < worker_deadline,
            "queued worker did not attempt synchronization: {}",
            daemon_error_log(&data_dir)
        );
        thread::sleep(Duration::from_millis(20));
    }

    // The next installed binary can open both projects immediately, through
    // both the CLI's bound declaration and the TUI's selected declaration.
    for (repo, workspace) in [(&first, workspace), (&second, second_scope.0)] {
        let workspace_id = workspace.to_string();
        let listed = usagi_command(
            home.path(),
            Channel::Local,
            repo.path(),
            &[
                "session".as_ref(),
                "resume-inventory".as_ref(),
                workspace_id.as_ref(),
            ],
        )
        .output()
        .unwrap();
        assert!(
            listed.status.success(),
            "{}",
            String::from_utf8_lossy(&listed.stderr)
        );
    }
    let auth =
        usagi_daemon::infrastructure::unix_transport::read_current_client_auth_token(&data_dir);
    let mut reopened = IpcClient::connect_with_auth(
        connect_current(&data_dir).unwrap(),
        client_incarnation().to_owned(),
        OperationId::new().to_string(),
        ClientPolicy::cli(),
        shipping_build_identity(),
        selected_second.clone(),
        auth.as_deref(),
    )
    .expect("the second project still opens without a workspace ownership conflict");
    assert_eq!(daemon_pid(&data_dir), old_pid);
    wait_for_terminal_text(&mut reopened, &terminal, "shell-ready");
    first_client
        .request(DaemonRequest::Terminal {
            action: TerminalAction::Input,
            payload: serde_json::to_value(TerminalRequest::Input {
                terminal,
                subscription,
                input_seq: 0,
                input_operation: Some(OperationId::new()),
                bytes: b"finish-multi-workspace-update\n".to_vec(),
            })
            .unwrap(),
        })
        .expect("the original connection still delivers input to the same PTY");
    // Keep both projects' resident connections open, as a TUI would. No
    // second update/restart command is needed after the final PTY exits.
    let deadline = Instant::now() + DAEMON_READINESS_TIMEOUT;
    loop {
        assert_no_daemon_panic(&data_dir, "waiting for the queued daemon update");
        let changed = fs::read(data_dir.join("daemon/daemon.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
            .is_some_and(|record| record["pid"].as_u64() != Some(old_pid));
        let worker_finished = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(data_dir.join("daemon/pending-update-worker.lock"))
            .is_ok_and(|file| fs2::FileExt::try_lock_exclusive(&file).is_ok());
        if changed && !data_dir.join("daemon/pending-update.json").exists() && worker_finished {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "queued update did not finish: {}",
            daemon_error_log(&data_dir)
        );
        thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(
        fs::read_to_string(&shell_spawns).unwrap().lines().count(),
        1
    );
    drop((first_client, second_client, reopened));
    wait_for_dead(worker_pid);
    assert_ne!(daemon_pid(&data_dir), old_pid);
    let successor_auth =
        usagi_daemon::infrastructure::unix_transport::read_current_client_auth_token(&data_dir);
    let mut successor_second = IpcClient::connect_with_auth(
        connect_current(&data_dir).unwrap(),
        client_incarnation().to_owned(),
        OperationId::new().to_string(),
        ClientPolicy::cli(),
        shipping_build_identity(),
        selected_second,
        successor_auth.as_deref(),
    )
    .expect("the idle predecessor released the second project's workspace fence");
    assert_eq!(available_scope(&mut successor_second).0, second_scope.0);
    drop(successor_second);
    daemon_fixture::reap(home.path());
    let _ = old_daemon.terminate_and_wait(Duration::from_secs(2));
}

#[test]
fn managed_update_defers_multi_workspace_agents_without_suggesting_a_handoff() {
    let _serial = serial();
    let first = fixture_repo();
    let second = fixture_repo();
    let home = short_dir("usagi-");
    let bin = home.path().join("bin");
    let agent_spawns = home.path().join("agent-spawn-count");
    write_restartable_codex(&bin, &agent_spawns);
    let _daemon = start_daemon_with_source_identity(
        first.path(),
        home.path(),
        &bin,
        Path::new("/bin/sh"),
        &"a".repeat(64),
    );
    let data_dir = channel_data_dir(home.path());
    let mut owner = client(&data_dir);
    let (workspace, session, _) = available_scope(&mut owner);
    let _ = launch(&mut owner, workspace, session, None);
    wait_for_spawns(&agent_spawns, 1);
    let auth =
        usagi_daemon::infrastructure::unix_transport::read_current_client_auth_token(&data_dir);
    let mut second_client = IpcClient::connect_with_auth(
        connect_current(&data_dir).unwrap(),
        client_incarnation().to_owned(),
        OperationId::new().to_string(),
        ClientPolicy::cli(),
        shipping_build_identity(),
        usagi_core::infrastructure::ipc::ClientWorkspace::Selected {
            root: usagi_core::infrastructure::paths::wire_workspace_root(
                fs::canonicalize(second.path()).unwrap(),
            ),
        },
        auth.as_deref(),
    )
    .unwrap();
    assert_ne!(available_scope(&mut second_client).0, workspace);
    let old_pid = daemon_pid(&data_dir);
    let old_registry = read_registry_document(&data_dir).unwrap().unwrap();
    let old_children = live_process_identities(&data_dir);

    let sync = usagi_command(
        home.path(),
        Channel::Local,
        second.path(),
        &["daemon".as_ref(), "sync-after-update".as_ref()],
    )
    .env("USAGI_UPDATE_SYNC_OUTCOMES", "1")
    .output()
    .unwrap();
    let output = String::from_utf8_lossy(&sync.stdout);
    assert_eq!(
        sync.status.code(),
        Some(3),
        "{output}{}",
        String::from_utf8_lossy(&sync.stderr)
    );
    assert!(
        output.contains("deferred to preserve 2 workspace connection(s)"),
        "{output}"
    );
    assert!(!output.contains("--restart-agents"), "{output}");
    assert!(output.contains("finish live runtimes"), "{output}");
    assert_eq!(daemon_pid(&data_dir), old_pid);
    assert_eq!(
        read_registry_document(&data_dir).unwrap().unwrap(),
        old_registry
    );
    assert_eq!(live_process_identities(&data_dir), old_children);
    assert_eq!(
        fs::read_to_string(&agent_spawns).unwrap().lines().count(),
        1
    );
}

#[test]
fn managed_update_defers_live_agent_handoff_without_reporting_an_update_failure() {
    let _serial = serial();
    let repo = fixture_repo();
    let home = short_dir("usagi-");
    let bin = home.path().join("bin");
    let agent_spawns = home.path().join("agent-spawn-count");
    write_restartable_codex(&bin, &agent_spawns);
    let _daemon = start_daemon_with_source_identity(
        repo.path(),
        home.path(),
        &bin,
        Path::new("/bin/sh"),
        &"a".repeat(64),
    );
    let data_dir = channel_data_dir(home.path());
    let mut owner = client(&data_dir);
    let (workspace, session, _) = available_scope(&mut owner);
    let _ = launch(&mut owner, workspace, session, None);
    wait_for_spawns(&agent_spawns, 1);
    let old_pid = daemon_pid(&data_dir);
    let old_locator = read_locator(&data_dir.join("daemon")).unwrap();

    let sync = usagi_command(
        home.path(),
        Channel::Local,
        repo.path(),
        &["daemon".as_ref(), "sync-after-update".as_ref()],
    )
    .env("USAGI_UPDATE_SYNC_OUTCOMES", "1")
    .output()
    .expect("managed update reports its deferred outcome");
    assert_eq!(sync.status.code(), Some(3));
    assert!(sync.stderr.is_empty(), "{:?}", sync.stderr);
    let output = String::from_utf8_lossy(&sync.stdout);
    assert!(
        output.contains("deferred to preserve 1 Agent connection"),
        "{output}"
    );
    assert!(output.contains("--restart-agents"), "{output}");
    assert_eq!(daemon_pid(&data_dir), old_pid);
    assert_eq!(read_locator(&data_dir.join("daemon")).unwrap(), old_locator);
    assert!(alive(old_pid));

    let legacy = usagi_command(
        home.path(),
        Channel::Local,
        repo.path(),
        &["daemon".as_ref(), "sync-after-update".as_ref()],
    )
    .env_remove("USAGI_UPDATE_SYNC_OUTCOMES")
    .output()
    .expect("an older embedded installer can still complete an update");
    assert!(legacy.status.success());
    assert_eq!(legacy.stderr, [] as [u8; 0]);
    assert!(String::from_utf8_lossy(&legacy.stdout).contains("deferred to preserve"));
    assert_eq!(daemon_pid(&data_dir), old_pid);
    assert_eq!(read_locator(&data_dir.join("daemon")).unwrap(), old_locator);
    assert_eq!(
        fs::read_to_string(&agent_spawns).unwrap().lines().count(),
        1
    );
}

#[test]
#[allow(clippy::too_many_lines)] // Two workspace identities survive two real managed transitions.
fn managed_update_restarts_agents_across_workspaces_and_reports_progress() {
    let _serial = serial();
    let first = fixture_repo();
    let second = fixture_repo();
    let home = short_dir("usagi-");
    let bin = home.path().join("bin");
    let agent_spawns = home.path().join("agent-spawn-count");
    write_workspace_codex(&bin, &agent_spawns, first.path(), second.path());
    let daemon = start_daemon_with_source_identity(
        first.path(),
        home.path(),
        &bin,
        Path::new("/bin/sh"),
        &"a".repeat(64),
    );
    let data_dir = channel_data_dir(home.path());
    let fixture_path = format!("{}:{FIXTURE_SYSTEM_PATH}", bin.display());
    Storage::new(&data_dir)
        .save_settings(&Settings {
            env: [("PATH".to_owned(), fixture_path.clone())].into(),
            ..Settings::default()
        })
        .unwrap();
    let mut owner = client(&data_dir);
    let first_scope = available_scope(&mut owner);
    let _ = launch(&mut owner, first_scope.0, first_scope.1, None);
    let auth =
        usagi_daemon::infrastructure::unix_transport::read_current_client_auth_token(&data_dir);
    let mut second_client = IpcClient::connect_with_auth(
        connect_current(&data_dir).unwrap(),
        client_incarnation().to_owned(),
        OperationId::new().to_string(),
        ClientPolicy::cli(),
        shipping_build_identity(),
        usagi_core::infrastructure::ipc::ClientWorkspace::Selected {
            root: usagi_core::infrastructure::paths::wire_workspace_root(
                fs::canonicalize(second.path()).unwrap(),
            ),
        },
        auth.as_deref(),
    )
    .unwrap();
    let second_scope = available_scope(&mut second_client);
    assert_ne!(first_scope.0, second_scope.0);
    let _ = launch(&mut second_client, second_scope.0, second_scope.1, None);
    wait_for_spawns(&agent_spawns, 2);

    let mut sync = usagi_command(
        home.path(),
        Channel::Local,
        second.path(),
        &[
            "daemon".as_ref(),
            "sync-after-update".as_ref(),
            "--restart-agents".as_ref(),
        ],
    );
    sync.env("PATH", fixture_path)
        .env("USAGI_UPDATE_SYNC_OUTCOMES", "1")
        .env("USAGI_UPDATE_PROGRESS", "1")
        .env(
            usagi_core::usecase::claude_sandbox::PASSTHROUGH_ENVIRONMENT_VARIABLE,
            "1",
        );
    // Keep both old client handles alive. They no longer own control admission
    // after commit and must not prevent the idle workspace fence from moving.
    for transition in 1..=2 {
        let old_pid = daemon_pid(&data_dir);
        let result = sync.output().unwrap();
        assert!(
            result.status.success(),
            "{}{}\n{}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr),
            daemon_error_log(&data_dir)
        );
        assert_ne!(daemon_pid(&data_dir), old_pid);
        wait_for_spawns(&agent_spawns, 2 + 2 * transition);
        let progress = String::from_utf8_lossy(&result.stderr);
        assert!(progress.contains("[###---] 3/6"), "{progress}");
        assert!(progress.contains("[######] 6/6"), "{progress}");
        assert!(!progress.contains('\x1b'));
        assert!(!data_dir.join("daemon/agent-restart.json").exists());
        assert!(!data_dir.join("daemon/agent-restart-intent.json").exists());
        for (root, scope, conversation) in [
            (first.path(), first_scope, "fixture-first"),
            (second.path(), second_scope, "fixture-second"),
        ] {
            let current_auth =
                usagi_daemon::infrastructure::unix_transport::read_current_client_auth_token(
                    &data_dir,
                );
            let mut current = IpcClient::connect_with_auth(
                connect_current(&data_dir).unwrap(),
                client_incarnation().to_owned(),
                OperationId::new().to_string(),
                ClientPolicy::cli(),
                shipping_build_identity(),
                usagi_core::infrastructure::ipc::ClientWorkspace::Selected {
                    root: usagi_core::infrastructure::paths::wire_workspace_root(
                        fs::canonicalize(root).unwrap(),
                    ),
                },
                current_auth.as_deref(),
            )
            .unwrap();
            let reply = current
                .request(DaemonRequest::AgentInventory {
                    workspace: scope.0,
                    caller_context: None,
                })
                .unwrap();
            let body = match reply {
                DaemonReply::Ok(body) | DaemonReply::Accepted { body, .. } => body,
            };
            let inventory: usagi_core::domain::agent::AgentInventory =
                serde_json::from_value(body).unwrap();
            assert_eq!(
                inventory
                    .runtimes
                    .iter()
                    .filter(|item| item.state == AgentRuntimeInventoryState::Live)
                    .count(),
                1,
                "{inventory:?}"
            );
            let spawns = fs::read_to_string(&agent_spawns).unwrap();
            let resumes = spawns
                .lines()
                .filter(|line| {
                    line.starts_with(&format!("{conversation}:"))
                        && line.contains(&format!("resume {conversation}"))
                })
                .collect::<Vec<_>>();
            assert_eq!(resumes.len(), transition, "{spawns}");
            assert!(
                resumes.iter().all(|line| line.ends_with(" -- continue")),
                "{spawns}"
            );
        }
    }
    drop((owner, second_client));
    daemon_fixture::reap(home.path());
    drop(daemon);
}

/// Raw IPC must protect unfinished recovery even when its caller bypasses the
/// CLI's machine-wide lifecycle lock and pending-transaction preflight.
#[test]
#[allow(clippy::too_many_lines)] // One IPC refusal proves recovery custody, runtime, and authority remain untouched.
fn rollover_preserves_an_earlier_unfinished_agent_recovery() {
    let _serial = serial();
    let repo = fixture_repo();
    let home = short_dir("usagi-");
    let bin = home.path().join("bin");
    let spawns = home.path().join("agent-spawn-count");
    write_restartable_codex(&bin, &spawns);
    let daemon = start_daemon(repo.path(), home.path(), &bin, None);
    let data = channel_data_dir(home.path());
    let mut owner = client(&data);
    let (workspace, session, _) = available_scope(&mut owner);
    let _ = launch(&mut owner, workspace, session, None);
    wait_for_spawns(&spawns, 1);
    let expected = vec![usagi_core::domain::agent::AgentIntegrationRevision {
        profile_id: AgentProfileId::new("codex").unwrap(),
        revision: 1,
    }];
    let reply = owner
        .request(DaemonRequest::PlanDaemonRestartAgents {
            expected: expected.clone(),
            force: true,
        })
        .unwrap();
    let (DaemonReply::Ok(body) | DaemonReply::Accepted { body, .. }) = reply;
    let plan: usagi_core::domain::agent::DaemonRestartAgentPlan =
        serde_json::from_value(body).unwrap();
    assert_eq!(plan.agents.len(), 1);
    let original_runtime = plan.agents[0].runtime.clone();
    let old_pid = daemon_pid(&data);
    let old_locator = read_locator(&data.join("daemon")).unwrap();

    // A prior workspace's durable identity is temporarily unavailable. Its
    // recovery must remain pending; an unrelated live Agent is not permission
    // to replace that custody with the next restart's selection.
    let mut unavailable = plan.agents[0].clone();
    let missing_workspace = WorkspaceId::new();
    unavailable.runtime.terminal.workspace_id = missing_workspace;
    unavailable.target.workspace_id = missing_workspace;
    let earlier_operation = OperationId::new().to_string();
    let pending = serde_json::json!({
        "schema_version": 1,
        "operation_id": earlier_operation,
        "from_generation": read_registry_document(&data).unwrap().unwrap().current.unwrap(),
        "workspace_root": repo.path(),
        "agents": [{
            "resume_operation_id": OperationId::new().to_string(),
            "agent": unavailable,
            "completed": false,
            "continue_work": true,
        }],
    });
    let pending_path = data.join("daemon/agent-restart.json");
    usagi_core::infrastructure::persistence::json_file::write_atomic(
        &data.join("daemon"),
        &pending_path,
        &pending,
    )
    .unwrap();

    let standby = Daemon {
        child: usagi_command(
            home.path(),
            Channel::Local,
            repo.path(),
            &["daemon".as_ref(), "serve".as_ref(), "--standby".as_ref()],
        )
        .env("PATH", format!("{}:{FIXTURE_SYSTEM_PATH}", bin.display()))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap(),
    };
    let deadline = Instant::now() + DAEMON_READINESS_TIMEOUT;
    loop {
        if read_registry_document(&data)
            .unwrap()
            .unwrap()
            .generations
            .iter()
            .any(|entry| entry.process.pid == standby.child.id() && entry.is_build_verified())
        {
            break;
        }
        let errors = daemon_error_log(&data);
        assert!(!errors.contains("daemon panicked"), "{errors}");
        assert!(
            Instant::now() < deadline,
            "standby never verified: {errors}"
        );
        thread::sleep(Duration::from_millis(20));
    }
    for restart_agents in [
        Some(usagi_core::infrastructure::ipc::DaemonRestartAgents {
            expected,
            runtimes: vec![original_runtime],
            force: true,
        }),
        None,
    ] {
        let result = owner.request(DaemonRequest::Rollover {
            operation_id: OperationId::new().to_string(),
            restart_agents,
        });
        let retained = fs::read_to_string(&pending_path)
            .ok()
            .and_then(|body| serde_json::from_str::<serde_json::Value>(&body).ok());
        assert_eq!(
            retained.as_ref(),
            Some(&pending),
            "an unfinished recovery was replaced: {result:?}; {}",
            daemon_error_log(&data)
        );
        let refusal = result.unwrap_err().to_string();
        assert!(refusal.contains("still recovering"), "{refusal}");
    }
    assert_eq!(daemon_pid(&data), old_pid);
    assert_eq!(read_locator(&data.join("daemon")).unwrap(), old_locator);
    assert_eq!(fs::read_to_string(&spawns).unwrap().lines().count(), 1);
    daemon_fixture::reap(home.path());
    drop((owner, standby, daemon));
}

/// A launched Agent owns a daemon-minted MCP credential before its MCP child
/// connects. Plain replacement must preserve that authority by refusing the
/// rollover, while the explicit Agent-restart path stops and exactly resumes it.
#[test]
#[allow(clippy::too_many_lines)] // One shipping transition proves refusal, handoff, and exact resume.
fn root_restart_refuses_then_explicitly_resumes_an_unclaimed_agent_credential() {
    let _serial = serial();
    let repo = fixture_repo();
    let home = short_dir("usagi-");
    let bin = home.path().join("bin");
    let agent_spawns = home.path().join("agent-spawn-count");
    // The provider missed SessionStart. A later tool hook must supply the
    // exact conversation before restart stops anything.
    write_restartable_codex_with_capture(&bin, &agent_spawns, false);

    let fixture_path = format!("{}:{FIXTURE_SYSTEM_PATH}", bin.display());
    let daemon = start_daemon(repo.path(), home.path(), &bin, None);
    let data_dir = channel_data_dir(home.path());
    Storage::new(&data_dir)
        .save_settings(&Settings {
            // A replacement resolves the current integration from the successor's
            // configuration instead of inheriting the old Agent process environment.
            env: [("PATH".to_owned(), fixture_path.clone())].into(),
            ..Settings::default()
        })
        .unwrap();
    let mut owner = client(&data_dir);
    let (workspace, session, _) = available_scope(&mut owner);
    let _ = launch(&mut owner, workspace, session, None);
    wait_for_spawns(&agent_spawns, 1);
    let old_pid = daemon_pid(&data_dir);
    let old_locator = read_locator(&data_dir.join("daemon")).unwrap();

    let restart_cwd = short_dir("restart-cwd-");
    let mut refused_command = usagi_command(
        home.path(),
        Channel::Local,
        restart_cwd.path(),
        &["daemon".as_ref(), "restart".as_ref()],
    );
    refused_command.env("PATH", &fixture_path).env(
        usagi_core::usecase::claude_sandbox::PASSTHROUGH_ENVIRONMENT_VARIABLE,
        "1",
    );
    let refused = refused_command
        .output()
        .expect("the shipping restart command returns");
    assert!(!refused.status.success());
    assert!(
        String::from_utf8_lossy(&refused.stderr)
            .contains("daemon-provisioned MCP caller credential(s) remain"),
        "{}{}",
        String::from_utf8_lossy(&refused.stdout),
        String::from_utf8_lossy(&refused.stderr)
    );
    // The refusal protected these conversations, and `--restart-agents` is the
    // route that clears exactly this refusal, so the shipping message names it
    // rather than only the destructive one.
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("--restart-agents"),
        "{}{}",
        String::from_utf8_lossy(&refused.stdout),
        String::from_utf8_lossy(&refused.stderr)
    );
    assert_eq!(daemon_pid(&data_dir), old_pid);
    assert_eq!(read_locator(&data_dir.join("daemon")).unwrap(), old_locator);
    assert!(alive(old_pid));

    drop(owner);

    let mut restart_command = usagi_command(
        home.path(),
        Channel::Local,
        restart_cwd.path(),
        &[
            "daemon".as_ref(),
            "restart".as_ref(),
            "--restart-agents".as_ref(),
        ],
    );
    restart_command.env("PATH", fixture_path).env(
        usagi_core::usecase::claude_sandbox::PASSTHROUGH_ENVIRONMENT_VARIABLE,
        "1",
    );
    let restarted = restart_command
        .output()
        .expect("the explicit Agent restart returns");
    assert!(
        restarted.status.success(),
        "{}{}",
        String::from_utf8_lossy(&restarted.stdout),
        String::from_utf8_lossy(&restarted.stderr)
    );
    assert!(String::from_utf8_lossy(&restarted.stdout).contains("restarted 1 Agent(s)"));
    wait_for_spawns(&agent_spawns, 2);
    let spawns = fs::read_to_string(&agent_spawns).unwrap();
    let spawns = spawns.lines().collect::<Vec<_>>();
    assert_eq!(spawns.len(), 2);
    assert!(
        spawns[1].contains("resume fixture-codex-session") && spawns[1].ends_with(" -- continue"),
        "{spawns:?}"
    );
    assert!(
        !data_dir.join("daemon/agent-restart.json").exists(),
        "restart success requires durable Agent recovery to be complete"
    );
    assert_ne!(daemon_pid(&data_dir), old_pid);
    let mut current = client(&data_dir);
    let inventory = current
        .request(DaemonRequest::AgentInventory {
            workspace,
            caller_context: None,
        })
        .expect("the successor reports the resumed Agent");
    let body = match inventory {
        DaemonReply::Ok(body) | DaemonReply::Accepted { body, .. } => body,
    };
    let inventory: usagi_core::domain::agent::AgentInventory =
        serde_json::from_value(body).unwrap();
    assert_eq!(
        inventory
            .runtimes
            .iter()
            .filter(|item| item.state == AgentRuntimeInventoryState::Live)
            .count(),
        1,
        "successor inventory: {inventory:?}; invocations: {}; {}",
        fs::read_to_string(&agent_spawns).unwrap_or_default(),
        daemon_error_log(&data_dir)
    );
    drop(current);

    // A later deliberate restart is a new transition, not a replay of the
    // completed handoff above. It must stop and resume the replacement Agent
    // exactly once under a fresh operation identity.
    let first_successor_pid = daemon_pid(&data_dir);
    let restarted_again = restart_command
        .output()
        .expect("a second explicit Agent restart returns");
    assert!(
        restarted_again.status.success(),
        "{}{}",
        String::from_utf8_lossy(&restarted_again.stdout),
        String::from_utf8_lossy(&restarted_again.stderr)
    );
    assert_ne!(daemon_pid(&data_dir), first_successor_pid);
    wait_for_spawns(&agent_spawns, 3);
    assert!(!data_dir.join("daemon/agent-restart.json").exists());
    daemon_fixture::reap(home.path());
    drop(daemon);
}

/// W2 transfers recovery custody to the successor daemon, not to the CLI which
/// requested the handoff. Killing that CLI while successor readiness is held
/// must therefore leave a durable plan which the daemon finishes exactly once.
#[test]
#[allow(clippy::too_many_lines)] // One requester-loss crash boundary is exercised end to end.
fn root_restart_recovers_agents_after_requester_exit() {
    let _serial = serial();
    let repo = fixture_repo();
    let home = short_dir("usagi-");
    let bin = home.path().join("bin");
    let agent_spawns = home.path().join("agent-spawn-count");
    let block = home.path().join("block-successor-readiness");
    let probed = home.path().join("successor-readiness-probed");
    let release = home.path().join("release-successor-readiness");
    write_recovery_gated_codex(&bin, &agent_spawns, &block, &probed, &release);

    let fixture_path = format!("{}:{FIXTURE_SYSTEM_PATH}", bin.display());
    let daemon = start_daemon(repo.path(), home.path(), &bin, None);
    let data_dir = channel_data_dir(home.path());
    Storage::new(&data_dir)
        .save_settings(&Settings {
            env: [("PATH".to_owned(), fixture_path.clone())].into(),
            ..Settings::default()
        })
        .unwrap();
    let mut owner = client(&data_dir);
    let (workspace, session, _) = available_scope(&mut owner);
    let _ = launch(&mut owner, workspace, session, None);
    wait_for_spawns(&agent_spawns, 1);
    drop(owner);
    let old_pid = daemon_pid(&data_dir);
    fs::write(&block, "").unwrap();

    let restart_cwd = short_dir("restart-cwd-");
    let mut command = usagi_command(
        home.path(),
        Channel::Local,
        restart_cwd.path(),
        &[
            "daemon".as_ref(),
            "restart".as_ref(),
            "--restart-agents".as_ref(),
            "--force".as_ref(),
        ],
    );
    command.env("PATH", &fixture_path).env(
        usagi_core::usecase::claude_sandbox::PASSTHROUGH_ENVIRONMENT_VARIABLE,
        "1",
    );
    let mut requester = command.spawn().expect("the restart requester starts");
    let pending = data_dir.join("daemon/agent-restart.json");
    let deadline = Instant::now() + Duration::from_secs(20);
    while published_daemon_pid(&data_dir).is_none_or(|pid| pid == old_pid)
        || !pending.is_file()
        || !probed.is_file()
    {
        assert!(
            Instant::now() < deadline,
            "successor did not reach the held recovery boundary:\n{}",
            daemon_error_log(&data_dir)
        );
        assert!(
            requester.try_wait().unwrap().is_none(),
            "requester returned before durable Agent recovery completed"
        );
        thread::sleep(Duration::from_millis(20));
    }

    requester.kill().expect("the requester is still alive");
    requester.wait().unwrap();
    fs::write(&release, "").unwrap();

    let deadline = Instant::now() + Duration::from_secs(20);
    while pending.exists()
        || fs::read_to_string(&agent_spawns).map_or_default(|body| body.lines().count()) != 2
    {
        assert!(
            Instant::now() < deadline,
            "successor did not finish requester-independent recovery:\n{}",
            daemon_error_log(&data_dir)
        );
        thread::sleep(Duration::from_millis(20));
    }
    assert!(
        !data_dir.join("daemon/agent-restart-intent.json").exists(),
        "daemon recovery also owns continuation intent cleanup after requester exit"
    );
    let mut current = client(&data_dir);
    let inventory = current
        .request(DaemonRequest::AgentInventory {
            workspace,
            caller_context: None,
        })
        .expect("the successor serves recovered Agent inventory");
    let body = match inventory {
        DaemonReply::Ok(body) | DaemonReply::Accepted { body, .. } => body,
    };
    let inventory: usagi_core::domain::agent::AgentInventory =
        serde_json::from_value(body).unwrap();
    assert_eq!(
        inventory
            .runtimes
            .iter()
            .filter(|item| item.state == AgentRuntimeInventoryState::Live)
            .count(),
        1
    );
    drop(current);
    daemon_fixture::reap(home.path());
    drop(daemon);
}

/// A planned `daemon stop` must not destroy a live PTY, and an explicit
/// `--force` must still be able to.
///
/// This drives the shipping binary end to end: a real daemon process owning a
/// real generic-terminal child, and the same `usagi daemon …` verbs an operator
/// runs. The refusal has to be observable there, not only in the usecase.
///
/// `daemon restart` deliberately does *not* refuse here any more: a planned
/// restart with live runtime stages a standby and hands authority over through a
/// gated rollover (#572). That two-process handoff is exercised as a product E2E
/// by #574; this test keeps the unchanged `daemon stop` refusal (#507).
#[test]
fn root_planned_stop_refuses_while_a_terminal_is_live() {
    let _serial = serial();
    let repo = fixture_repo();
    let home = short_dir("usagi-");
    let bin = home.path().join("bin");
    fs::create_dir(&bin).unwrap();
    let count = home.path().join("shell-spawn-count");
    let shell = bin.join("fixture-shell");
    write_shell(&shell, &count);
    let _daemon = start_daemon(repo.path(), home.path(), &bin, Some(&shell));
    let data_dir = channel_data_dir(home.path());
    let mut client = client(&data_dir);
    let (workspace, session, worktree) = available_scope(&mut client);

    let DaemonReply::Ok(launched) = client
        .request(DaemonRequest::Terminal {
            action: TerminalAction::Launch,
            payload: serde_json::to_value(TerminalRequest::Launch {
                intent: TerminalLaunchIntent {
                    request: TerminalLaunchRequest {
                        profile_id: TerminalProfileId::new("login-shell").unwrap(),
                        scope: TerminalLaunchScope {
                            workspace_id: workspace,
                            session_id: Some(session),
                            worktree_id: worktree,
                        },
                    },
                    geometry: TerminalGeometry { cols: 80, rows: 24 },
                    launch_operation: None,
                },
            })
            .unwrap(),
        })
        .expect("the fixture login shell launches")
    else {
        panic!("generic terminal launch is synchronous");
    };
    let terminal: TerminalRef = serde_json::from_value(launched["terminal"].clone()).unwrap();
    let owner_pid = daemon_pid(&data_dir);
    let child_pid = live_terminal_pid(&data_dir);

    let lifecycle = |args: &[&str]| {
        let mut command = usagi_command(
            home.path(),
            Channel::Local,
            repo.path(),
            &args.iter().map(OsStr::new).collect::<Vec<_>>(),
        );
        command.output().expect("the shipping binary runs")
    };

    // The planned stop refuses, names what it saved, and names the missing
    // prerequisite that would otherwise have preserved it.
    let args = &["daemon", "stop"][..];
    let refused = lifecycle(args);
    let message = String::from_utf8_lossy(&refused.stderr).into_owned()
        + &String::from_utf8_lossy(&refused.stdout);
    assert!(!refused.status.success(), "{args:?} was not refused");
    assert!(
        message.contains("1 generic terminal(s)"),
        "{args:?}: {message}"
    );
    assert!(message.contains("--force"), "{args:?}: {message}");
    assert!(
        message_free_of_effect(&data_dir, owner_pid, child_pid),
        "a refused transition changed the daemon or its child"
    );
    // The terminal is not merely alive: it is still the same owned runtime, so a
    // client can keep using the exact ref it already holds.
    assert_eq!(live_terminal_ref(&data_dir), terminal);

    // Giving the runtime up explicitly is what actually stops the daemon: the
    // owner clears its exact lifecycle record only after retiring its endpoint.
    let forced = lifecycle(&["daemon", "stop", "--force"]);
    assert!(
        forced.status.success(),
        "{}",
        String::from_utf8_lossy(&forced.stderr)
    );
    assert!(
        !data_dir.join("daemon/daemon.json").exists(),
        "the forced stop left the lifecycle record behind"
    );
    wait_for_dead(child_pid);
}

/// The exact ref of the single live generic terminal.
fn live_terminal_ref(data_dir: &Path) -> TerminalRef {
    live_terminal(data_dir).0
}

/// The OS pid of the single live generic terminal's child.
fn live_terminal_pid(data_dir: &Path) -> u64 {
    live_terminal(data_dir).1
}

fn live_terminal(data_dir: &Path) -> (TerminalRef, u64) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let records = durable_records(data_dir);
        let found = records
            .iter()
            .find(|record| record["state"] == "running" && record["terminal"].is_object())
            .and_then(|record| {
                let terminal = serde_json::from_value(record["terminal"].clone()).ok()?;
                Some((terminal, record["process"]["pid"].as_u64()?))
            });
        if let Some(found) = found {
            return found;
        }
        assert!(
            Instant::now() < deadline,
            "no live generic terminal was persisted: {records:?}"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

/// The production records every retained owner shard holds.
///
/// The durable runtime state is one document per owner generation now, and each
/// record travels as the opaque payload of its shard resource (#562). Reading them
/// back gives the tests the same record list the whole-snapshot stores used to
/// hold.
fn durable_records(data_dir: &Path) -> Vec<serde_json::Value> {
    let shards = data_dir.join("daemon").join("shards");
    let Ok(entries) = fs::read_dir(&shards) else {
        return Vec::new();
    };
    let mut records = Vec::new();
    for entry in entries.filter_map(Result::ok) {
        let path = entry.path();
        if path.extension().is_none_or(|extension| extension != "json") {
            continue;
        }
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        let Ok(document) = serde_json::from_str::<serde_json::Value>(&text) else {
            continue;
        };
        let Some(resources) = document["resources"].as_array() else {
            continue;
        };
        records.extend(resources.iter().filter_map(|resource| {
            serde_json::from_str::<serde_json::Value>(resource["payload"].as_str()?).ok()
        }));
    }
    records
}

fn live_process_identities(data_dir: &Path) -> Vec<(u64, String)> {
    let mut identities = durable_records(data_dir)
        .into_iter()
        .filter(|record| record["state"] == "running")
        .filter_map(|record| {
            Some((
                record["process"]["pid"].as_u64()?,
                record["process"]["start_identity"].as_str()?.to_owned(),
            ))
        })
        .collect::<Vec<_>>();
    identities.sort();
    identities
}

fn daemon_pid(data_dir: &Path) -> u64 {
    published_daemon_pid(data_dir).expect("daemon record contains a pid")
}

fn published_daemon_pid(data_dir: &Path) -> Option<u64> {
    let record = fs::read_to_string(data_dir.join("daemon/daemon.json")).ok()?;
    serde_json::from_str::<serde_json::Value>(&record).ok()?["pid"].as_u64()
}

/// Whether the refused transition left the owner and its child exactly as they
/// were.
fn message_free_of_effect(data_dir: &Path, owner: u64, child: u64) -> bool {
    alive(owner) && alive(child) && daemon_pid(data_dir) == owner
}

fn alive(pid: u64) -> bool {
    let Ok(pid) = i32::try_from(pid) else {
        return false;
    };
    // SAFETY: signal 0 only probes existence and permission.
    unsafe { libc::kill(pid, 0) == 0 }
}

/// Wait for a process this test never parented, so no zombie can be mistaken
/// for a survivor.
fn wait_for_dead(pid: u64) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while alive(pid) {
        assert!(Instant::now() < deadline, "process {pid} did not exit");
        thread::sleep(Duration::from_millis(20));
    }
}

/// Proposal 16 end-to-end verification against the shipping daemon binary:
/// a live generic terminal persists a screen checkpoint, survives a hard
/// `SIGKILL` daemon crash as an interrupted entry in `DaemonRequest::RestorePlan`,
/// renders its verified read-only screen via `TerminalAction::HistorySnapshot`,
/// and resumes cleanly (with idempotent replay and conflict on supersede) via
/// `TerminalAction::ResumeTerminal`.
#[test]
#[allow(clippy::too_many_lines)] // One SIGKILL -> restart -> history -> resume E2E flow.
fn sigkill_restart_restores_screen_checkpoint_and_resumes_generic_terminal_via_restore_plan() {
    use usagi_core::domain::restore_plan::{
        RestoreItemKind, RestoreResumeTarget, WorkspaceRestorePlan,
    };
    use usagi_tui::infrastructure::daemon_reply::{
        decode_history_snapshot, decode_restore_plan, decode_resume_terminal,
        history_snapshot_request, restore_plan_request, resume_terminal_request,
    };
    use usagi_tui::usecase::application::interrupted_tab::decode_history_screen;
    use usagi_tui::usecase::application::terminal_session::Geometry;

    let _serial = serial();
    let repo = fixture_repo();
    let home = short_dir("usagi-p16-");
    let bin = home.path().join("bin");
    fs::create_dir_all(&bin).unwrap();
    let shell_spawns = home.path().join("shell-spawns");
    let shell = home.path().join("fixture-shell.sh");
    fs::write(
        &shell,
        format!(
            "#!/bin/sh\nprintf 'spawn\\n' >> {}\nprintf 'CHECKPOINT-MARKER-42\\r\\n'\nwhile IFS= read -r line; do\n  printf 'echo:%s\\r\\n' \"$line\"\ndone\n",
            shell_quote(shell_spawns.to_str().unwrap()),
        ),
    )
    .unwrap();
    fs::set_permissions(&shell, fs::Permissions::from_mode(0o755)).unwrap();

    let data_dir = channel_data_dir(home.path());
    let daemon = start_daemon(repo.path(), home.path(), &bin, Some(&shell));
    let mut first = client(&data_dir);
    let (workspace, session, worktree_id) = available_scope(&mut first);

    let launch_op = OperationId::new();
    let launch_intent = TerminalLaunchIntent {
        request: TerminalLaunchRequest {
            profile_id: TerminalProfileId::new("login-shell").unwrap(),
            scope: TerminalLaunchScope {
                workspace_id: workspace,
                session_id: Some(session),
                worktree_id,
            },
        },
        geometry: TerminalGeometry { cols: 80, rows: 24 },
        launch_operation: Some(launch_op),
    };
    let launch_reply = first
        .request(DaemonRequest::Terminal {
            action: TerminalAction::Launch,
            payload: serde_json::to_value(TerminalRequest::Launch {
                intent: launch_intent,
            })
            .unwrap(),
        })
        .expect("generic terminal launch succeeds");
    let launch_body = match launch_reply {
        DaemonReply::Ok(body) | DaemonReply::Accepted { body, .. } => body,
    };
    let original_terminal: TerminalRef =
        serde_json::from_value(launch_body["terminal"].clone()).unwrap();
    wait_for_terminal_text(&mut first, &original_terminal, "CHECKPOINT-MARKER-42");

    // Wait for the background ScreenCheckpoint worker to commit the screen
    // checkpoint reference into the durable terminal shard record.
    let checkpoint_deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let has_checkpoint = durable_records(&data_dir).iter().any(|record| {
            record["terminal"]["terminal_id"]
                == serde_json::Value::String(original_terminal.terminal_id.to_string())
                && record["screen_checkpoint"].is_object()
        });
        if has_checkpoint {
            break;
        }
        assert!(
            Instant::now() < checkpoint_deadline,
            "screen checkpoint was not persisted before SIGKILL: {:?}",
            durable_records(&data_dir)
        );
        thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(
        fs::read_to_string(&shell_spawns).unwrap().lines().count(),
        1
    );

    // Hard crash: SIGKILL via Daemon::drop (no graceful shutdown).
    drop(first);
    drop(daemon);

    // Cold restart with a fresh daemon generation.
    let _restarted = spawn_daemon(repo.path(), home.path(), &bin, Some(&shell));
    let mut restarted_client = client(&data_dir);

    // Reading the restore plan must not auto-spawn anything.
    let plan_reply = restarted_client
        .request(restore_plan_request(workspace))
        .expect("restore plan succeeds after cold restart");
    let plan_body = match plan_reply {
        DaemonReply::Ok(body) | DaemonReply::Accepted { body, .. } => body,
    };
    let plan: WorkspaceRestorePlan =
        decode_restore_plan(&plan_body, workspace).expect("restore plan decodes");
    assert_eq!(plan.workspace_id, workspace);
    assert_eq!(plan.items.len(), 1, "unexpected restore plan: {plan:?}");
    let item = &plan.items[0];
    assert_eq!(item.kind, RestoreItemKind::Terminal);
    assert_eq!(item.session_id, Some(session));
    assert_eq!(item.source_terminal, original_terminal);
    assert!(
        item.resumable,
        "interrupted generic terminal should be resumable: {item:?}"
    );
    let checkpoint_ref = item
        .screen_checkpoint
        .clone()
        .expect("persisted screen checkpoint reference must be exposed in restore plan");
    let resume_target = match item.target.clone() {
        Some(RestoreResumeTarget::Terminal(target)) => target,
        other => panic!("expected terminal resume target, got {other:?}"),
    };
    assert_eq!(
        fs::read_to_string(&shell_spawns).unwrap().lines().count(),
        1,
        "cold restart and restore plan read must never auto-spawn a shell"
    );

    // Read-only HistorySnapshot returns the verified last screen without spawning.
    let history_reply = restarted_client
        .request(history_snapshot_request(
            original_terminal.clone(),
            checkpoint_ref,
        ))
        .expect("history snapshot succeeds for committed checkpoint");
    let history_body = match history_reply {
        DaemonReply::Ok(body) | DaemonReply::Accepted { body, .. } => body,
    };
    let decoded_reply =
        decode_history_snapshot(&history_body, &original_terminal).expect("history reply decodes");
    let screen_history =
        decode_history_screen(&decoded_reply).expect("checkpoint decodes into VT screen");
    assert!(
        screen_history
            .banner()
            .starts_with("[History · last observed ")
            && screen_history.banner().ends_with(" UTC · not live]"),
        "unexpected history banner: {}",
        screen_history.banner()
    );
    assert!(
        screen_history
            .rows
            .iter()
            .any(|row| row.contains("CHECKPOINT-MARKER-42")),
        "expected marker in persisted screen history rows: {:?}",
        screen_history.rows
    );
    assert_eq!(
        fs::read_to_string(&shell_spawns).unwrap().lines().count(),
        1,
        "history snapshot must remain strictly read-only"
    );

    // Explicit ResumeTerminal launches exactly one replacement live shell.
    let resume_op = OperationId::new();
    let geometry = Geometry { cols: 80, rows: 24 };
    let resumed_reply = restarted_client
        .request(resume_terminal_request(
            resume_op,
            resume_target.clone(),
            geometry,
        ))
        .expect("explicit terminal resume succeeds");
    let resumed_body = match resumed_reply {
        DaemonReply::Ok(body) | DaemonReply::Accepted { body, .. } => body,
    };
    let resumed_terminal =
        decode_resume_terminal(&resumed_body, resume_op).expect("resumed terminal decodes");
    assert_eq!(resumed_terminal.workspace_id, workspace);
    assert_eq!(resumed_terminal.session_id, Some(session));
    assert_ne!(resumed_terminal.terminal_id, original_terminal.terminal_id);
    assert_ne!(
        resumed_terminal.daemon_generation,
        original_terminal.daemon_generation
    );
    wait_for_terminal_text(
        &mut restarted_client,
        &resumed_terminal,
        "CHECKPOINT-MARKER-42",
    );
    assert_eq!(
        fs::read_to_string(&shell_spawns).unwrap().lines().count(),
        2
    );

    // Idempotent replay with the same operation returns the exact same replacement.
    let replay_reply = restarted_client
        .request(resume_terminal_request(
            resume_op,
            resume_target.clone(),
            geometry,
        ))
        .expect("idempotent terminal resume replay succeeds");
    let replay_body = match replay_reply {
        DaemonReply::Ok(body) | DaemonReply::Accepted { body, .. } => body,
    };
    let replayed_terminal =
        decode_resume_terminal(&replay_body, resume_op).expect("replay decodes");
    assert_eq!(replayed_terminal, resumed_terminal);
    assert_eq!(
        fs::read_to_string(&shell_spawns).unwrap().lines().count(),
        2,
        "idempotent replay must not spawn a third shell"
    );

    // A second distinct operation against the superseded source is rejected with Conflict.
    let conflict = restarted_client
        .request(resume_terminal_request(
            OperationId::new(),
            resume_target,
            geometry,
        ))
        .expect_err("resuming an already superseded source must fail");
    assert!(
        matches!(
            conflict,
            ClientError::Protocol(ref err) if err.code == ErrorCode::RevisionConflict
        ),
        "expected RevisionConflict error, got {conflict:?}"
    );

    // After resume, the superseded terminal no longer appears in the restore plan.
    let after_reply = restarted_client
        .request(restore_plan_request(workspace))
        .expect("restore plan succeeds after resume");
    let after_body = match after_reply {
        DaemonReply::Ok(body) | DaemonReply::Accepted { body, .. } => body,
    };
    let after_plan = decode_restore_plan(&after_body, workspace).expect("after plan decodes");
    assert!(
        after_plan.items.is_empty(),
        "resumed terminal should leave restore plan empty: {after_plan:?}"
    );
    assert_no_daemon_panic(&data_dir, "proposal 16 sigkill restore E2E");
}

#[test]
fn manual_launch_forwards_allowed_model_and_rejects_unlisted_model() {
    let _serial = serial();
    let repo = fixture_repo();
    fs::create_dir_all(repo.path().join(".usagi")).unwrap();
    fs::write(
        repo.path().join(".usagi/config.toml"),
        "[agents.agy]\nmodels = [\"gemini-2.5-pro\"]\n",
    )
    .unwrap();

    let home = short_dir("usagi-");
    let bin = home.path().join("bin");
    let count = home.path().join("spawn-count");
    let argv_path = home.path().join("agy-argv");
    write_restartable_agy(&bin, &count, &argv_path);

    let _daemon = start_daemon(repo.path(), home.path(), &bin, None);
    let data_dir = channel_data_dir(home.path());
    let mut client = client(&data_dir);
    let (workspace, session, _) = available_scope(&mut client);

    // Unlisted model fails closed with InvalidArgument and never spawns the CLI.
    let rejected = client
        .request(DaemonRequest::Agent {
            operation_id: OperationId::new().to_string(),
            intent: AgentLaunchIntent {
                workspace,
                session: Some(session),
                profile: Some(AgentProfileId::new("agy").unwrap()),
                model: Some(
                    usagi_core::domain::agent::ModelSelector::new("unlisted-model").unwrap(),
                ),
            },
        })
        .expect_err("unlisted model must fail closed");
    assert!(
        matches!(
            rejected,
            ClientError::Protocol(ref err) if err.code == ErrorCode::InvalidArgument
        ),
        "expected InvalidArgument error, got {rejected:?}"
    );
    assert!(!count.exists(), "rejected model must not spawn the CLI");

    // Allowed workspace model is admitted and passed via `--model <slug>` to the real CLI process.
    let allowed_intent = AgentLaunchIntent {
        workspace,
        session: Some(session),
        profile: Some(AgentProfileId::new("agy").unwrap()),
        model: Some(usagi_core::domain::agent::ModelSelector::new("gemini-2.5-pro").unwrap()),
    };
    let op = OperationId::new().to_string();
    let reply = client
        .request(DaemonRequest::Agent {
            operation_id: op.clone(),
            intent: allowed_intent.clone(),
        })
        .expect("allowed model launch succeeds");
    let body = match reply {
        DaemonReply::Ok(body) | DaemonReply::Accepted { body, .. } => body,
    };
    assert_agent_identity(&body, &op, &allowed_intent);
    wait_for_spawns(&count, 1);

    let spawned_args = nul_arguments(&argv_path);
    assert!(
        spawned_args
            .windows(2)
            .any(|pair| pair == ["--model", "gemini-2.5-pro"]),
        "expected --model gemini-2.5-pro in spawned argv: {spawned_args:?}"
    );
    assert_no_daemon_panic(&data_dir, "manual launch model selector E2E");
}
