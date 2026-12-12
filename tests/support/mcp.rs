//! Production-process MCP test support.
//!
//! Tests using this module talk to the shipping `usagi mcp` binary over its
//! stdio JSON-RPC interface. The MCP process autostarts the shipping daemon;
//! both global data and the git workspace are isolated per harness.

#![cfg(unix)]

use std::ffi::CString;
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use usagi_core::domain::id::{OperationId, SessionId, WorkspaceId};
use usagi_core::domain::{agent::AgentProfileId, settings::Settings};
use usagi_core::infrastructure::client::{ClientPolicy, DaemonClient, IpcClient};
use usagi_core::infrastructure::ipc::ClientWorkspace;
use usagi_core::infrastructure::ipc::{
    AgentLaunchIntent, DaemonReply, DaemonRequest, SessionAction,
};
use usagi_core::infrastructure::store::workspace::Storage;
use usagi_daemon::infrastructure::unix_transport::{connect_current, ensure_private_dir_all};

use super::daemon::{Channel, HeavyE2eLock, heavy_e2e_lock, reap, usagi_command};

/// Claude は必ず OS sandbox launcher の中で起動するため、`bwrap` を持たない Linux CI では
/// fail-closed で起動が拒否される。この debug ビルド専用 seam は launcher と `--settings` フックの
/// live 配線をそのまま通したまま拘束だけを外し、E2E を platform 非依存にする
/// （[`usagi_core::usecase::claude_sandbox::passthrough_requested`]）。
const SANDBOX_PASSTHROUGH: &str =
    usagi_core::usecase::claude_sandbox::PASSTHROUGH_ENVIRONMENT_VARIABLE;

fn shipping_build_identity() -> usagi_core::infrastructure::ipc::BuildIdentity {
    usagi_core::infrastructure::ipc::build_identity(
        env!("CARGO_PKG_VERSION"),
        env!("USAGI_BUILD_COMMIT"),
        env!("USAGI_BUILD_TARGET"),
        env!("USAGI_BUILD_PROFILE"),
        env!("USAGI_BUILD_SOURCE_ID"),
    )
}

pub struct McpHarness {
    workspace: tempfile::TempDir,
    cwd: PathBuf,
    home: tempfile::TempDir,
    /// この harness が起動する usagi の runtime channel。data directory の割り付けと
    /// `USAGI_RUNTIME_MODE` の両方がここから決まる。
    channel: Channel,
    fixture_bin: PathBuf,
    fixture_log: PathBuf,
    fixture_argv: PathBuf,
    fixture_mcp_input: PathBuf,
    fixture_mcp_output: PathBuf,
    process: McpProcess,
    last_initialize: Value,
    _heavy_e2e: HeavyE2eLock,
}

#[derive(Clone)]
pub struct FixtureArgv {
    pub runtime: String,
    pub arguments: Vec<String>,
    pub system_prompt: Option<String>,
}

struct McpProcess {
    child: Option<Child>,
    stdin: Box<dyn Write>,
    stdout: Box<dyn BufRead>,
    next_id: u64,
}

impl McpHarness {
    #[must_use]
    pub fn start() -> Self {
        Self::start_at(Channel::Local, None, None, false)
    }

    /// production channel（`USAGI_RUNTIME_MODE=production`）で起動する。
    ///
    /// production は `$USAGI_HOME` 自体を selected directory にする唯一の mode なので、
    /// 「base と selected の関係」を base 側から間違えても local では露見しない。
    #[must_use]
    pub fn start_in_production() -> Self {
        Self::start_at(Channel::Production, None, None, false)
    }

    /// Every shipping Agent grammar, including Antigravity.
    #[must_use]
    pub fn start_with_all_agents() -> Self {
        Self::start_at(Channel::Local, None, None, true)
    }

    #[must_use]
    pub fn start_in_session(name: &str) -> Self {
        Self::start_at(Channel::Local, Some(name), None, false)
    }

    #[must_use]
    pub fn start_with_tool_availability(memory: bool) -> Self {
        Self::start_at(Channel::Local, None, Some(memory), false)
    }

    #[allow(clippy::too_many_lines)] // One fixture setup keeps its workspace, daemon, and Agent paths aligned.
    fn start_at(
        channel: Channel,
        session: Option<&str>,
        tool_availability: Option<bool>,
        all_agents: bool,
    ) -> Self {
        let heavy_e2e = heavy_e2e_lock();
        let workspace = short_dir("usagi-mcp-workspace-");
        git(workspace.path(), &["init", "-q"]);
        git(
            workspace.path(),
            &["config", "user.email", "mcp-e2e@example.test"],
        );
        git(workspace.path(), &["config", "user.name", "MCP E2E"]);
        fs::write(workspace.path().join("README.md"), "fixture\n").unwrap();
        git(workspace.path(), &["add", "README.md"]);
        git(workspace.path(), &["commit", "-qm", "fixture"]);

        let home = short_dir("usagi-mcp-home-");
        // production channel では `$USAGI_HOME` 自体が daemon の data directory になるため、
        // 私有ディレクトリ（0700）でなければ endpoint 検証に落ちる。local channel の
        // `<home>/local` は usagi 自身が 0700 で作るのでこの差は現れない。
        fs::set_permissions(home.path(), fs::Permissions::from_mode(0o700))
            .expect("private daemon data directory");
        configure_tool_availability(channel, home.path(), tool_availability);
        let fixture_bin = home.path().join("fixture-bin");
        let fixture_log = home.path().join("fixture-agent.log");
        let fixture_argv = home.path().join("fixture-argv");
        let fixture_mcp_input = home.path().join("fixture-mcp.in");
        let fixture_mcp_output = home.path().join("fixture-mcp.out");
        make_fifo(&fixture_mcp_input);
        make_fifo(&fixture_mcp_output);
        fs::create_dir(&fixture_bin).unwrap();
        fs::create_dir(&fixture_argv).unwrap();
        install_fixture_agent(
            &fixture_bin,
            "codex",
            &fixture_log,
            &fixture_argv,
            &fixture_mcp_input,
            &fixture_mcp_output,
        );
        install_fixture_agent(
            &fixture_bin,
            "claude",
            &fixture_log,
            &fixture_argv,
            &fixture_mcp_input,
            &fixture_mcp_output,
        );
        if all_agents {
            install_fixture_agent(
                &fixture_bin,
                "agy",
                &fixture_log,
                &fixture_argv,
                &fixture_mcp_input,
                &fixture_mcp_output,
            );
        }
        fs::create_dir(workspace.path().join(".usagi")).unwrap();
        fs::write(
            workspace.path().join(".usagi/config.toml"),
            if all_agents {
                "[agents.codex]\nmodels = [\"fixture-codex\"]\n[agents.claude]\nmodels = [\"fixture-claude\"]\n[agents.agy]\nmodels = [\"fixture-agy\"]\n"
            } else {
                "[agents.codex]\nmodels = [\"fixture-codex\"]\n[agents.claude]\nmodels = [\"fixture-claude\"]\n"
            },
        )
        .unwrap();
        git(workspace.path(), &["add", ".usagi/config.toml"]);
        git(workspace.path(), &["commit", "-qm", "fixture agent config"]);
        let cwd = session.map_or_else(
            || workspace.path().to_path_buf(),
            |name| {
                let sessions = workspace.path().join(".usagi/sessions");
                fs::create_dir_all(&sessions).unwrap();
                let cwd = sessions.join(name);
                let branch = format!("test/{name}");
                git(
                    workspace.path(),
                    &[
                        "worktree",
                        "add",
                        "-q",
                        "-b",
                        &branch,
                        cwd.to_str().unwrap(),
                    ],
                );
                cwd
            },
        );

        let path = format!(
            "{}:{}",
            fixture_bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        // A real managed session is reached only after its repository root has
        // been adopted. `daemon start` deliberately starts without selecting a
        // workspace, so follow it with the same explicit Selected handshake a
        // surface uses before asking the session-scoped MCP client to bind.
        // Cold-start admission intentionally refuses an otherwise unknown
        // `.usagi/sessions/*` path.
        if session.is_some() {
            let status = usagi_command(
                home.path(),
                channel,
                workspace.path(),
                &["daemon".as_ref(), "start".as_ref()],
            )
            .env("PATH", &path)
            .env("HOME", home.path())
            .env(SANDBOX_PASSTHROUGH, "1")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .expect("fixture daemon starts from its repository root");
            assert!(status.success(), "fixture root daemon did not start");
            let deadline = Instant::now() + Duration::from_secs(10);
            let data_dir = channel.data_dir(home.path());
            let stream = loop {
                if let Ok(stream) = connect_current(&data_dir) {
                    break stream;
                }
                assert!(
                    Instant::now() < deadline,
                    "fixture daemon socket was not published"
                );
                thread::sleep(Duration::from_millis(20));
            };
            let auth = usagi_daemon::infrastructure::unix_transport::read_current_client_auth_token(
                &data_dir,
            );
            let _opening = IpcClient::connect_with_auth(
                stream,
                "mcp-fixture-workspace-opener".into(),
                OperationId::new().to_string(),
                ClientPolicy::cli(),
                shipping_build_identity(),
                ClientWorkspace::Selected {
                    root: usagi_core::infrastructure::paths::wire_workspace_root(
                        workspace.path().canonicalize().unwrap(),
                    ),
                },
                auth.as_deref(),
            )
            .expect("fixture explicitly opens its repository root");
        }
        let mut child = usagi_command(home.path(), channel, &cwd, &["mcp".as_ref()])
            .env("PATH", &path)
            .env("HOME", home.path())
            .env(SANDBOX_PASSTHROUGH, "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("shipping usagi mcp process starts");
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let mut harness = Self {
            workspace,
            cwd,
            home,
            channel,
            fixture_bin,
            fixture_log,
            fixture_argv,
            fixture_mcp_input,
            fixture_mcp_output,
            process: McpProcess {
                child: Some(child),
                stdin: Box::new(stdin),
                stdout: Box::new(stdout),
                next_id: 1,
            },
            last_initialize: Value::Null,
            _heavy_e2e: heavy_e2e,
        };
        let initialized = harness.request(
            "initialize",
            &json!({"protocolVersion":"2025-06-18","clientInfo":{"name":"production-e2e","version":"1"}}),
        );
        assert_eq!(initialized["result"]["serverInfo"]["name"], "usagi");
        initialized["result"]["capabilities"]["tools"]
            .as_object()
            .expect("initialize advertises tools");
        harness.last_initialize = initialized;
        harness.initialized();
        harness
    }

    #[must_use]
    pub fn initialize_result(&self) -> &Value {
        &self.last_initialize["result"]
    }

    pub fn request(&mut self, method: &str, params: &Value) -> Value {
        let id = self.process.next_id;
        self.process.next_id += 1;
        let request = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        writeln!(self.process.stdin, "{request}").unwrap();
        self.process.stdin.flush().unwrap();
        let mut line = String::new();
        self.process.stdout.read_line(&mut line).unwrap();
        if line.is_empty() {
            let mut stderr = String::new();
            if let Some(child) = self.process.child.as_mut()
                && let Some(mut pipe) = child.stderr.take()
            {
                pipe.read_to_string(&mut stderr).unwrap();
            }
            panic!(
                "MCP process closed before response {id}: fixture={} stderr={stderr}",
                fs::read_to_string(&self.fixture_log).unwrap_or_default()
            );
        }
        let response: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(response["id"], id);
        response
    }

    fn initialized(&mut self) {
        writeln!(
            self.process.stdin,
            "{}",
            json!({"jsonrpc":"2.0","method":"notifications/initialized"})
        )
        .unwrap();
        self.process.stdin.flush().unwrap();
    }

    pub fn tool(&mut self, name: &str, arguments: &Value) -> Value {
        self.request("tools/call", &json!({"name": name, "arguments": arguments}))
    }

    pub fn tools(&mut self) -> Vec<Value> {
        self.request("tools/list", &json!({}))["result"]["tools"]
            .as_array()
            .unwrap()
            .clone()
    }

    #[must_use]
    pub fn workspace(&self) -> &Path {
        self.workspace.path()
    }

    #[must_use]
    pub fn cwd(&self) -> &Path {
        &self.cwd
    }

    /// この harness が起動した daemon の selected data directory。
    #[must_use]
    pub fn data_dir(&self) -> PathBuf {
        self.channel.data_dir(self.home.path())
    }

    /// Persist the v1-only setting shape without passing it through the v2
    /// settings serializer. Migration regressions use this to prove that stale
    /// user data cannot affect a shipping Agent launch.
    pub fn write_legacy_local_llm_settings(&self) {
        let data_dir = self.data_dir();
        fs::create_dir_all(&data_dir).unwrap();
        fs::write(
            data_dir.join("settings.json"),
            r#"{"local_llm":{"enabled":true,"model":"qwen2.5-coder:7b"}}"#,
        )
        .unwrap();
    }

    /// `$USAGI_HOME`（mode を適用する前の base）。
    #[must_use]
    pub fn home(&self) -> &Path {
        self.home.path()
    }

    #[must_use]
    pub fn fixture_bin(&self) -> &Path {
        &self.fixture_bin
    }

    #[must_use]
    pub fn fixture_log(&self) -> &Path {
        &self.fixture_log
    }

    /// Captured child argv, preserving opaque argument boundaries with NUL
    /// framing. Callers deliberately decide what is safe to include in an
    /// assertion message.
    pub fn fixture_argv(&self) -> Vec<FixtureArgv> {
        let mut paths = fs::read_dir(&self.fixture_argv)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect::<Vec<_>>();
        paths.sort();
        paths
            .into_iter()
            .filter_map(|path| {
                let runtime = path
                    .file_name()
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .split('.')
                    .next()
                    .unwrap()
                    .to_owned();
                let context_path = path.with_extension("context");
                let bytes = fs::read(path).unwrap();
                if bytes.last() != Some(&0) {
                    return None;
                }
                let arguments = bytes
                    .split(|byte| *byte == 0)
                    .filter(|argument| !argument.is_empty())
                    .map(|argument| String::from_utf8(argument.to_vec()))
                    .collect::<Result<Vec<_>, _>>()
                    .ok()?;
                let system_prompt = fs::read(context_path)
                    .ok()
                    .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
                    .and_then(|value| {
                        value["injectSteps"][0]["ephemeralMessage"]
                            .as_str()
                            .map(str::to_owned)
                    });
                Some(FixtureArgv {
                    runtime,
                    arguments,
                    system_prompt,
                })
            })
            .collect()
    }

    /// Replace one fixture runtime before dispatching it. Follow-up MCP suites
    /// use this seam to make a worker call `agent_complete` or `agent_fail`
    /// without relying on a real provider login. Scripts that invoke the shipping
    /// binary use `"$USAGI_E2E_USAGI"`; materialization preserves metacharacters
    /// such as a literal `$HOME` in Cargo's target path.
    pub fn replace_fixture_agent(&self, runtime: &str, script: &str) {
        assert!(matches!(runtime, "codex" | "claude"));
        let executable = self.fixture_bin.join(runtime);
        fs::write(
            &executable,
            materialize_fixture_script(script, &self.fixture_log, &self.fixture_argv),
        )
        .unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// Launch a long-lived caller Agent in a managed session (`mcp-caller`) and
    /// switch this harness to the canonical MCP child which that Agent starts
    /// inside its own PTY process group.
    pub fn launch_caller(&mut self) -> String {
        self.launch_caller_target(true, true)
    }

    /// Launch a long-lived root-scoped Director Agent (`session: None`) and
    /// switch this harness to the canonical MCP child started inside its PTY
    /// process group.
    pub fn launch_root_caller(&mut self) -> String {
        self.launch_caller_target(false, true)
    }

    /// Replace one fixture runtime with a wrapper that spawns `usagi mcp`
    /// through an intermediate child shell (grandchild depth 2, matching
    /// `node`/`bwrap`/shell-wrapped provider launchers).
    pub fn install_grandchild_mcp_wrapper(&self, runtime: &str) {
        assert!(matches!(runtime, "codex" | "claude"));
        let relay_lock = self.fixture_mcp_input.with_extension("lock");
        let script = format!(
            "#!/bin/sh\nif {{ [ \"$1\" = login ] && [ \"$2\" = status ]; }} || {{ [ \"$1\" = auth ] && [ \"$2\" = status ]; }} || [ \"$1\" = models ]; then exit 0; fi\nprintf 'spawn:%s\\n' \"${{0##*/}}\" >> \"$USAGI_MCP_FIXTURE_LOG\"\nprintf 'fixture-ready\\n' >> \"$USAGI_MCP_FIXTURE_LOG\"\nif mkdir \"{}\" 2>/dev/null; then\n  cd \"$USAGI_WORKSPACE_ROOT\" || exit 1\n  while true; do\n    /bin/sh -c '\"$1\" mcp; rc=$?; exit $rc' _ \"$USAGI_E2E_USAGI\" < \"{}\" > \"{}\" 2>&1\n    printf 'mcp-exit:%s\\n' \"$?\" >> \"$USAGI_MCP_FIXTURE_LOG\"\n  done\nelse\n  while IFS= read -r line; do printf 'fixture-input:%s\\n' \"$line\"; done\nfi\n",
            relay_lock.display(),
            self.fixture_mcp_input.display(),
            self.fixture_mcp_output.display()
        );
        self.replace_fixture_agent(runtime, &script);
    }

    /// Launchs the fixture Agent without requiring it to host an MCP facade.
    pub fn launch_caller_without_mcp(&mut self) {
        drop(self.launch_caller_target(true, false));
    }

    fn launch_caller_target(&mut self, in_session: bool, connect_mcp: bool) -> String {
        if in_session {
            let created = self.tool("session_create", &json!({"name":"mcp-caller"}));
            assert!(created.get("error").is_none(), "{created}");
        }
        let mut client = self.daemon_client();
        let listed = client
            .request(DaemonRequest::Session {
                action: SessionAction::List,
                operation_id: OperationId::new().to_string(),
                payload: json!({}),
            })
            .unwrap();
        let body = match listed {
            DaemonReply::Accepted { body, .. } | DaemonReply::Ok(body) => body,
        };
        let workspace: WorkspaceId = serde_json::from_value(body["workspace_id"].clone()).unwrap();
        let session: Option<SessionId> = if in_session {
            Some(
                serde_json::from_value(
                    body["sessions"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .find(|session| session["name"] == "mcp-caller")
                        .unwrap()["session_id"]
                        .clone(),
                )
                .unwrap(),
            )
        } else {
            None
        };
        let launched = client
            .request(DaemonRequest::Agent {
                operation_id: OperationId::new().to_string(),
                intent: AgentLaunchIntent {
                    workspace,
                    session,
                    profile: Some(AgentProfileId::new("codex").unwrap()),
                    model: None,
                },
            })
            .unwrap();
        assert!(matches!(launched, DaemonReply::Accepted { .. }));
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if fs::read_to_string(&self.fixture_log)
                .is_ok_and(|log| log.lines().any(|line| line == "fixture-ready"))
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "canonical MCP child was not started"
            );
            thread::sleep(Duration::from_millis(20));
        }
        if !connect_mcp {
            return String::new();
        }
        if let Some(mut child) = self.process.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
        let input = OpenOptions::new()
            .write(true)
            .open(&self.fixture_mcp_input)
            .unwrap();
        let output = OpenOptions::new()
            .read(true)
            .open(&self.fixture_mcp_output)
            .unwrap();
        self.process = McpProcess {
            child: None,
            stdin: Box::new(input),
            stdout: Box::new(BufReader::new(output)),
            next_id: 1,
        };
        let initialized = self.request(
            "initialize",
            &json!({"protocolVersion":"2025-06-18","clientInfo":{"name":"claimed-child-e2e","version":"1"}}),
        );
        assert_eq!(initialized["result"]["serverInfo"]["name"], "usagi");
        self.last_initialize = initialized;
        self.initialized();
        String::new()
    }

    /// Restart only the stdio MCP facade with one daemon-provisioned caller
    /// credential. The already-running shipping daemon remains authoritative.
    pub fn restart_with_credential(&mut self, credential: &str) {
        assert!(
            credential.is_empty(),
            "caller bearer must never leave the MCP child"
        );
        let previous_exits = fs::read_to_string(&self.fixture_log)
            .unwrap_or_default()
            .lines()
            .filter(|line| line.starts_with("mcp-exit:"))
            .count();
        let placeholder = McpProcess {
            child: None,
            stdin: Box::new(OpenOptions::new().write(true).open("/dev/null").unwrap()),
            stdout: Box::new(BufReader::new(
                OpenOptions::new().read(true).open("/dev/null").unwrap(),
            )),
            next_id: 1,
        };
        drop(std::mem::replace(&mut self.process, placeholder));
        let deadline = Instant::now() + Duration::from_secs(1);
        let relay_restarted = loop {
            let exits = fs::read_to_string(&self.fixture_log)
                .unwrap_or_default()
                .lines()
                .filter(|line| line.starts_with("mcp-exit:"))
                .count();
            if exits > previous_exits {
                break true;
            }
            if Instant::now() >= deadline {
                break false;
            }
            thread::sleep(Duration::from_millis(20));
        };
        if relay_restarted {
            let input = OpenOptions::new()
                .write(true)
                .open(&self.fixture_mcp_input)
                .unwrap();
            let output = OpenOptions::new()
                .read(true)
                .open(&self.fixture_mcp_output)
                .unwrap();
            self.process = McpProcess {
                child: None,
                stdin: Box::new(input),
                stdout: Box::new(BufReader::new(output)),
                next_id: 1,
            };
        } else {
            let path = format!(
                "{}:{}",
                self.fixture_bin.display(),
                std::env::var("PATH").unwrap_or_default()
            );
            let mut child = usagi_command(
                self.home.path(),
                self.channel,
                self.workspace.path(),
                &["mcp".as_ref()],
            )
            .env("PATH", path)
            .env(SANDBOX_PASSTHROUGH, "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
            self.process = McpProcess {
                stdin: Box::new(child.stdin.take().unwrap()),
                stdout: Box::new(BufReader::new(child.stdout.take().unwrap())),
                child: Some(child),
                next_id: 1,
            };
        }
        let initialized = self.request(
            "initialize",
            &json!({"protocolVersion":"2025-06-18","clientInfo":{"name":"reconnected-child-e2e","version":"1"}}),
        );
        assert_eq!(initialized["result"]["serverInfo"]["name"], "usagi");
        self.last_initialize = initialized;
        self.initialized();
    }

    pub fn daemon_client(&self) -> IpcClient<std::os::unix::net::UnixStream> {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Ok(stream) = connect_current(&self.data_dir()) {
                let auth =
                    usagi_daemon::infrastructure::unix_transport::read_current_client_auth_token(
                        &self.data_dir(),
                    );
                return IpcClient::connect_with_auth(
                    stream,
                    "mcp-production-e2e".into(),
                    OperationId::new().to_string(),
                    ClientPolicy::cli(),
                    shipping_build_identity(),
                    super::daemon::client_workspace(&self.data_dir()),
                    auth.as_deref(),
                )
                .unwrap();
            }
            assert!(Instant::now() < deadline, "daemon socket was not published");
            thread::sleep(Duration::from_millis(20));
        }
    }
}

fn configure_tool_availability(channel: Channel, home: &Path, availability: Option<bool>) {
    let data_dir = channel.data_dir(home);
    ensure_private_dir_all(&data_dir).unwrap();
    let memory_enabled = availability.unwrap_or(Settings::default().memory_enabled);
    Storage::new(data_dir)
        .save_settings(&Settings {
            memory_enabled,
            ..Settings::default()
        })
        .unwrap();
}

impl Drop for McpHarness {
    fn drop(&mut self) {
        if let Some(child) = &mut self.process.child {
            let _ = child.kill();
            let _ = child.wait();
        }
        // graceful stop がタイムアウトしても、record の exact incarnation まで落として
        // MCP 経由で autostart した daemon を残さない。
        reap(self.home.path());
    }
}

fn make_fifo(path: &Path) {
    let path = CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
    // SAFETY: path is a NUL-terminated owned string and mode contains only permission bits.
    assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
}

fn short_dir(prefix: &str) -> tempfile::TempDir {
    tempfile::Builder::new()
        .prefix(prefix)
        .tempdir_in("/tmp")
        .expect("short paths keep Unix sockets below platform limits")
}

fn git(repo: &Path, args: &[&str]) {
    let status = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_INDEX_FILE")
        .status()
        .unwrap();
    assert!(status.success(), "git {args:?} failed");
}

/// Escapes one value already surrounded by POSIX shell double quotes.
/// Cargo target paths may contain a literal `$HOME`; fixture materialization
/// must preserve it as path text instead of evaluating it a second time.
fn shell_double_quote_content(value: &str) -> String {
    value
        .replace('\\', r"\\")
        .replace('"', r#"\""#)
        .replace('$', r"\$")
        .replace('`', r"\`")
}

fn materialize_fixture_script(script: &str, log: &Path, argv: &Path) -> String {
    let script = script
        .replace(
            "$USAGI_MCP_FIXTURE_LOG",
            &shell_double_quote_content(log.to_str().unwrap()),
        )
        .replace(
            "$USAGI_E2E_USAGI",
            &shell_double_quote_content(env!("CARGO_BIN_EXE_usagi")),
        );
    let capture = format!(
        "if ! {{ [ \"$1\" = login ] && [ \"$2\" = status ]; }} && ! {{ [ \"$1\" = auth ] && [ \"$2\" = status ]; }} && ! [ \"$1\" = models ]; then printf '%s\\0' \"$@\" > \"{}/${{0##*/}}.$$.argv\"; if [ \"${{0##*/}}\" = agy ]; then \"{}\" agy-system-prompt > \"{}/${{0##*/}}.$$.context\" || exit 18; fi; fi\n",
        argv.display(),
        shell_double_quote_content(env!("CARGO_BIN_EXE_usagi")),
        argv.display()
    );
    script.strip_prefix("#!/bin/sh\n").map_or_else(
        || format!("{capture}{script}"),
        |body| format!("#!/bin/sh\n{capture}{body}"),
    )
}

#[test]
fn fixture_materialization_preserves_shell_metacharacters_as_path_text() {
    let value = r#"/tmp/$HOME/`target`/a"b\c"#;
    let output = Command::new("/bin/sh")
        .args([
            "-c",
            &format!("printf '%s' \"{}\"", shell_double_quote_content(value)),
        ])
        .output()
        .unwrap();
    assert!(output.status.success());
    assert_eq!(output.stdout, value.as_bytes());
}

fn install_fixture_agent(
    bin: &Path,
    name: &str,
    log: &Path,
    argv: &Path,
    input: &Path,
    output: &Path,
) {
    let relay_lock = input.with_extension("lock");
    let agy_workspace_probe = if name == "agy" {
        r#"plugin_workspace=
conversation_id="fixture-agy-$$"
previous=
for argument in "$@"; do
  if [ "$previous" = --add-dir ]; then plugin_workspace="$argument"; fi
  if [ "$previous" = --conversation ]; then conversation_id="$argument"; fi
  previous="$argument"
done
plugin="$plugin_workspace/.agents"
[ -f "$plugin/mcp_config.json" ] || exit 11
[ -f "$plugin/hooks.json" ] || exit 12
grep -q '"mcpServers"' "$plugin/mcp_config.json" || exit 14
grep -q '"PreInvocation"' "$plugin/hooks.json" || exit 15
response=$(printf '{"conversationId":"%s","workspacePaths":["/fixture"]}' "$conversation_id" | "$USAGI_E2E_USAGI" agent-phase running --hook-event PreInvocation) || exit 16
[ "$response" = '{}' ] || exit 17
printf 'agy-workspace-ready\n' >> "$USAGI_MCP_FIXTURE_LOG"
"#
    } else {
        ""
    };
    let script = format!(
        "#!/bin/sh\nif {{ [ \"$1\" = login ] && [ \"$2\" = status ]; }} || {{ [ \"$1\" = auth ] && [ \"$2\" = status ]; }} || [ \"$1\" = models ]; then exit 0; fi\nprintf 'spawn:%s\\n' \"${{0##*/}}\" >> \"$USAGI_MCP_FIXTURE_LOG\"\nprintf 'credential:%s\\n' \"${{USAGI_MCP_CALLER_CREDENTIAL-unset}}\" >> \"$USAGI_MCP_FIXTURE_LOG\"\n{agy_workspace_probe}\nprintf 'fixture-ready\\n' >> \"$USAGI_MCP_FIXTURE_LOG\"\nif mkdir \"{}\" 2>/dev/null; then\n  cd \"$USAGI_WORKSPACE_ROOT\" || exit 1\n  while true; do\n    \"$USAGI_E2E_USAGI\" mcp < \"{}\" > \"{}\" 2>&1\n    printf 'mcp-exit:%s\\n' \"$?\" >> \"$USAGI_MCP_FIXTURE_LOG\"\n  done\nelse\n  while IFS= read -r line; do printf 'fixture-input:%s\\n' \"$line\"; done\nfi\n",
        relay_lock.display(),
        input.display(),
        output.display()
    );
    let executable = bin.join(name);
    fs::write(&executable, materialize_fixture_script(&script, log, argv)).unwrap();
    fs::set_permissions(&executable, fs::Permissions::from_mode(0o755)).unwrap();
}
