//! 完全な process argv を CLI parser に渡し、typed outcome を TUI / daemon / MCP
//! adapter へ接続する composition adapter。

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use usagi_cli::cli::{InstallerRequest, RunOutcome, TuiRequest};
use usagi_core::domain::AppInfo;
use usagi_core::infrastructure::client::{ClientPolicy, DaemonClient};
use usagi_core::infrastructure::ipc::{ClientError, DaemonReply};
use usagi_core::infrastructure::paths::DATA_DIR_ENV;
use usagi_core::usecase::claude_sandbox::{
    self, Platform, SandboxMode, SandboxPlan, SandboxRequest,
};
use usagi_tui::usecase::application::EntryScreen;

use super::{clean, daemon, tui};

// 各 `RunOutcome` を実行面へ接続するだけの routing match。arm が増えて 100 行を超えるが、
// 分割しても routing の一覧性が下がるだけなので too_many_lines を許容する。
#[coverage(off)] // Parsed action to production stdio composition.
pub(crate) fn dispatch(
    args: Vec<std::ffi::OsString>,
    out: &mut dyn Write,
    err: &mut dyn Write,
    info: &AppInfo,
) -> std::io::Result<ExitCode> {
    let outcome = usagi_cli::cli::run(args, info.version, out, err)?;
    action_io::execute_action(outcome, out, err, info)
}

/// How an MCP stdio process reaches the daemon.
///
/// A daemon-provisioned child receives the trusted workspace root in its
/// environment. The daemon that issued that value is necessarily already
/// running, and the child must claim its live parent runtime on that exact
/// daemon, so it only attaches. A manually started `usagi mcp` has no injected
/// root and retains cold-start authority.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum McpDaemonRoute {
    Attached,
    Bootstrap,
}

fn mcp_daemon_route(workspace_root: Option<&std::ffi::OsStr>) -> McpDaemonRoute {
    if workspace_root.is_some_and(|root| !root.is_empty()) {
        McpDaemonRoute::Attached
    } else {
        McpDaemonRoute::Bootstrap
    }
}

// Bind parsed outcomes directly to production stdin, process, daemon or terminal IO.
mod action_io {
    #![coverage(off)]

    use super::{
        AppInfo, ClientPolicy, DaemonClient, EntryScreen, ExitCode, LauncherPolicyInputs,
        McpDaemonRoute, PathBuf, RunOutcome, TuiRequest, Write, claude_sandbox, clean,
        cli_request_policy, daemon, doctor_exit_code, execute_self_update, exit_code,
        guard_workspace, managed_update_sync_exit_code, mcp_daemon_route,
        resolve_manual_memory_root, resolve_mcp_child_claim, tui, workspace_id_from_list_reply,
        write_client_error, write_daemon_outcome,
    };

    // Manual MCP calls this only after resolving the enabled tool families.
    fn manual_memory_root(root: &std::path::Path) -> std::io::Result<Option<PathBuf>> {
        let data_dir =
            usagi_core::infrastructure::paths::data_dir().map_err(std::io::Error::other)?;
        resolve_manual_memory_root(&data_dir, root)
    }

    #[allow(clippy::too_many_lines)] // 1 つの決定表を分けると読み手が追う状態が増えるため、この関数はまとめて置く。
    pub(super) fn execute_action(
        outcome: RunOutcome,
        out: &mut dyn Write,
        err: &mut dyn Write,
        info: &AppInfo,
    ) -> std::io::Result<ExitCode> {
        match outcome {
            RunOutcome::Exit(code) => Ok(exit_code(code)),
            RunOutcome::LaunchTui(TuiRequest::Welcome) => {
                tui::launch(out, info, &EntryScreen::Welcome, false)?;
                Ok(ExitCode::SUCCESS)
            }
            RunOutcome::LaunchTui(TuiRequest::Workspace { path }) => {
                let path = tui::resolve_workspace_path(&path.unwrap_or(std::env::current_dir()?))?;
                tui::launch(out, info, &EntryScreen::Workspace { path }, false)?;
                Ok(ExitCode::SUCCESS)
            }
            RunOutcome::LaunchTui(TuiRequest::Config) => {
                tui::launch(out, info, &EntryScreen::Config, false)?;
                Ok(ExitCode::SUCCESS)
            }
            RunOutcome::LaunchTui(TuiRequest::Doctor { fix }) => {
                Ok(doctor_exit_code(tui::launch_doctor(out, info, fix)?))
            }
            RunOutcome::LaunchDaemon(command) => {
                daemon::run(out, command, info, None).map(|()| ExitCode::SUCCESS)
            }
            RunOutcome::SyncDaemonAfterUpdate { restart_agents } => {
                match daemon::sync_after_update(out, ClientPolicy::cli(), info, restart_agents)? {
                    Ok(outcome) => {
                        let managed_request = std::env::var("USAGI_MANAGED_UPDATE").as_deref()
                            == Ok("1")
                            && std::env::var("USAGI_UPDATE_SYNC_RETRY").as_deref() != Ok("1");
                        let queued = managed_request
                            && matches!(outcome, daemon::ManagedUpdateSync::Deferred);
                        if queued {
                            daemon::schedule_deferred_update()?;
                            writeln!(
                                out,
                                "daemon sync: queued for automatic retry after live runtimes finish"
                            )?;
                        } else if managed_request {
                            // A successful update also retires a reservation
                            // whose detached worker exited before finishing.
                            let data_dir = daemon::prepare_private_data_dir()?;
                            daemon::complete_deferred_update(&data_dir)?;
                        }
                        Ok(managed_update_sync_exit_code(
                            outcome,
                            std::env::var("USAGI_UPDATE_SYNC_OUTCOMES").as_deref() == Ok("1"),
                            queued && std::env::var("USAGI_UPDATE_AUTO_SYNC").as_deref() == Ok("1"),
                        ))
                    }
                    Err(error) => {
                        write_client_error(err, "daemon synchronization refused", &error)?;
                        Ok(ExitCode::FAILURE)
                    }
                }
            }
            RunOutcome::RequestDaemonReplacement { force } => {
                match daemon::replace_running_daemon(out, ClientPolicy::cli(), force, info)? {
                    Ok(()) => Ok(ExitCode::SUCCESS),
                    Err(error) => {
                        write_client_error(err, "daemon replacement refused", &error)?;
                        Ok(ExitCode::FAILURE)
                    }
                }
            }
            RunOutcome::LaunchMcp => {
                let stdin = std::io::stdin();
                let workspace_root =
                    std::env::var_os(usagi_core::infrastructure::paths::WORKSPACE_ROOT_ENV);
                let route = mcp_daemon_route(workspace_root.as_deref());
                let client: Result<Box<dyn DaemonClient>, _> = match route {
                    // This child was provisioned by the daemon whose live
                    // Agent runtime it must claim. It runs in a sandbox that
                    // deliberately cannot write the data home's
                    // `bootstrap.lock`; cold-starting here would both fail
                    // that sandbox boundary and target a daemon that cannot
                    // know the parent runtime being claimed.
                    McpDaemonRoute::Attached => daemon::attached_client(ClientPolicy::mcp(), None)
                        .map(|client| Box::new(client) as Box<dyn DaemonClient>),
                    // A manually started MCP server remains a user entry
                    // surface and therefore keeps daemon autostart.
                    McpDaemonRoute::Bootstrap => daemon::policy_client(ClientPolicy::mcp())
                        .map(|client| Box::new(client) as Box<dyn DaemonClient>),
                };
                match client {
                    Ok(mut client) => {
                        let claim =
                            match resolve_mcp_child_claim(client.request(
                                usagi_core::infrastructure::ipc::DaemonRequest::McpChildClaim,
                            )) {
                                Ok(claim) => claim,
                                Err(message) => {
                                    writeln!(err, "{message}")?;
                                    return Ok(ExitCode::FAILURE);
                                }
                            };
                        if let Some(claim) = claim {
                            if let Some(store_root) = claim.store_root {
                                usagi_cli::mcp::serve_with_client_and_caller_for_claimed_child(
                                    stdin.lock(),
                                    out,
                                    info.version,
                                    &mut *client,
                                    usagi_cli::mcp::ClaimedMcpCaller {
                                        credential: &claim.credential,
                                        store_root: &store_root,
                                        memory_root: claim.memory_root.as_deref(),
                                        is_root: claim.is_root,
                                    },
                                )
                            } else {
                                // A compatible older daemon returns only the
                                // credential. Preserve that inter-version path
                                // until an explicit daemon restart upgrades it.
                                usagi_cli::mcp::serve_with_client_and_caller(
                                    stdin.lock(),
                                    out,
                                    info.version,
                                    &mut *client,
                                    &claim.credential,
                                )
                            }
                        } else {
                            // Manual MCP remains useful for unprivileged store and
                            // observation tools; caller-scoped mutation stays absent.
                            usagi_cli::mcp::serve_with_client_and_memory_root(
                                stdin.lock(),
                                out,
                                info.version,
                                &mut *client,
                                manual_memory_root,
                            )
                        }
                        .map(|()| ExitCode::SUCCESS)
                    }
                    Err(error) => {
                        writeln!(err, "daemon unavailable: {error}")?;
                        Ok(ExitCode::FAILURE)
                    }
                }
            }
            RunOutcome::MemoryHistory(action) => {
                let Some(root) = manual_memory_root(&std::env::current_dir()?)? else {
                    writeln!(
                        err,
                        "Memory history requires an adopted workspace. Run usagi open first."
                    )?;
                    return Ok(ExitCode::FAILURE);
                };
                let store = usagi_core::infrastructure::store::memory::MemoryStore::new(root);
                action.execute(&store, out)?;
                Ok(ExitCode::SUCCESS)
            }
            RunOutcome::Clean { apply, force } => clean::run(out, err, apply, force),
            RunOutcome::ForgetWorkspace { path, apply } => {
                let data =
                    usagi_core::infrastructure::paths::data_dir().map_err(std::io::Error::other)?;
                clean::forget(out, &data, &path, apply)
            }
            RunOutcome::CaptureCodexSession => {
                let stdin = std::io::stdin();
                let mut input = stdin.lock();
                let request = match usagi_cli::cli::hooks::codex_session_capture::request_from_hook(
                    &mut input, None,
                ) {
                    Ok(request) => request,
                    Err(error) => {
                        writeln!(err, "Codex session capture failed: {error}")?;
                        return Ok(ExitCode::FAILURE);
                    }
                };
                // A lifecycle hook reports to the daemon that launched this agent, so
                // that daemon is running by construction. Attach to it instead of
                // taking the cold-start path: the agent runs inside a sandbox whose
                // writable roots exclude the data home, so `bootstrap.lock` is
                // `PermissionDenied` there and every hook would fall through to the
                // broker and report `daemon transport is unavailable`. A per-tool-call
                // hook must not start a daemon, and must not pay bootstrap latency.
                match daemon::attached_client(ClientPolicy::cli(), None) {
                    Ok(mut client) => match client.request(request) {
                        Ok(_) => Ok(ExitCode::SUCCESS),
                        Err(error) => {
                            write_client_error(err, "Codex session capture failed", &error)?;
                            Ok(ExitCode::FAILURE)
                        }
                    },
                    Err(error) => {
                        write_client_error(err, "Codex session capture failed", &error)?;
                        Ok(ExitCode::FAILURE)
                    }
                }
            }
            RunOutcome::ReportAgentPhase { phase, hook_event } => {
                let stdin = std::io::stdin();
                let mut input = stdin.lock();
                let request = match usagi_cli::cli::hooks::agent_phase::request_from_hook(
                    &mut input,
                    &phase,
                    hook_event.as_deref(),
                    None,
                ) {
                    Ok(Some(request)) => request,
                    Ok(None) => {
                        if let Some(response) =
                            usagi_cli::cli::hooks::agent_phase::response_for_declared_event(
                                hook_event.as_deref(),
                            )
                        {
                            writeln!(out, "{response}")?;
                        }
                        return Ok(ExitCode::SUCCESS);
                    }
                    Err(error) => {
                        writeln!(err, "agent phase report failed: {error}")?;
                        return Ok(ExitCode::FAILURE);
                    }
                };
                // A lifecycle hook reports to the daemon that launched this agent, so
                // that daemon is running by construction. Attach to it instead of
                // taking the cold-start path: the agent runs inside a sandbox whose
                // writable roots exclude the data home, so `bootstrap.lock` is
                // `PermissionDenied` there and every hook would fall through to the
                // broker and report `daemon transport is unavailable`. A per-tool-call
                // hook must not start a daemon, and must not pay bootstrap latency.
                match daemon::attached_client(ClientPolicy::cli(), None) {
                    Ok(mut client) => match usagi_cli::cli::hooks::agent_phase::report_to_daemon(
                        &mut client,
                        request,
                    ) {
                        Ok(_) => {
                            if let Some(response) =
                                usagi_cli::cli::hooks::agent_phase::response_for_declared_event(
                                    hook_event.as_deref(),
                                )
                            {
                                writeln!(out, "{response}")?;
                            }
                            Ok(ExitCode::SUCCESS)
                        }
                        Err(error) => {
                            write_client_error(err, "agent phase report failed", &error)?;
                            Ok(ExitCode::FAILURE)
                        }
                    },
                    Err(error) => {
                        write_client_error(err, "agent phase report failed", &error)?;
                        Ok(ExitCode::FAILURE)
                    }
                }
            }
            RunOutcome::EmitAgySystemPrompt => {
                let prompt = std::env::var(usagi_daemon::usecase::agy::SYSTEM_PROMPT_ENV).ok();
                if usagi_cli::cli::hooks::agy_system_prompt::write_response(prompt.as_deref(), out)
                    .is_ok()
                {
                    Ok(ExitCode::SUCCESS)
                } else {
                    writeln!(err, "AGY system context is unavailable")?;
                    Ok(ExitCode::FAILURE)
                }
            }
            RunOutcome::GuardWorkspace => guard_workspace(out),
            RunOutcome::ClaudeSandbox {
                mode,
                agent,
                protected_root,
                backend,
                tmpdir,
                home,
                cache_dir,
                writable_roots,
                read_only_roots,
                deny_read_roots,
                command,
            } => claude_sandbox(
                mode,
                agent.as_deref(),
                LauncherPolicyInputs {
                    protected_root,
                    backend,
                    tmpdir,
                    home,
                    cache_dir,
                    writable_roots,
                    read_only_roots,
                    deny_read_roots,
                },
                command,
                err,
            ),
            RunOutcome::DaemonRequest { request, format } => {
                let policy = cli_request_policy(&request);
                match daemon::policy_client(policy) {
                    Ok(mut client) => {
                        write_daemon_outcome(client.request(request), format, out, err)
                    }
                    Err(error) => {
                        write_client_error(err, "daemon unavailable", &error)?;
                        Ok(ExitCode::FAILURE)
                    }
                }
            }
            RunOutcome::CurrentWorkspaceResumeInventory { format } => {
                match daemon::policy_client(ClientPolicy::cli()) {
                    Ok(mut client) => {
                        let list_request =
                            usagi_core::infrastructure::ipc::DaemonRequest::Session {
                                action: usagi_core::infrastructure::ipc::SessionAction::List,
                                operation_id: usagi_core::domain::id::OperationId::new().as_str(),
                                payload: serde_json::json!({}),
                            };
                        match client.request(list_request) {
                            Ok(reply) => match workspace_id_from_list_reply(&reply) {
                                Ok(workspace) => write_daemon_outcome(
                                    client.request(
                                        usagi_core::infrastructure::ipc::DaemonRequest::AgentInventory {
                                            workspace,
                                            caller_context: None,
                                        },
                                    ),
                                    format,
                                    out,
                                    err,
                                ),
                                Err(message) => {
                                    writeln!(err, "daemon request failed: {message}")?;
                                    Ok(ExitCode::FAILURE)
                                }
                            },
                            Err(error) => {
                                write_client_error(err, "daemon request failed", &error)?;
                                Ok(ExitCode::FAILURE)
                            }
                        }
                    }
                    Err(error) => {
                        write_client_error(err, "daemon unavailable", &error)?;
                        Ok(ExitCode::FAILURE)
                    }
                }
            }
            RunOutcome::SelfUpdate(request) => execute_self_update(&request, out, err),
        }
    }
}

fn cli_request_policy(request: &usagi_core::infrastructure::ipc::DaemonRequest) -> ClientPolicy {
    match request {
        usagi_core::infrastructure::ipc::DaemonRequest::Session { action, .. } => {
            ClientPolicy::cli_session(*action)
        }
        _ => ClientPolicy::cli(),
    }
}

#[coverage(off)] // coverage: reason=real_io owner=root-cli expires=2027-01-31 tests=installer_identity_failure_has_zero_process_effects
fn execute_self_update(
    request: &InstallerRequest,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> std::io::Result<ExitCode> {
    // The installer inherits the process streams so progress and failures stay
    // visible while network and verification work is running. Flush the CLI's
    // preamble first so it cannot appear after the child output.
    out.flush()?;
    err.flush()?;
    execute_self_update_with(request, out, err, &mut |script, select_version| {
        let mut command = update_installer_command(
            select_version,
            request.restart_agents(),
            std::env::var_os(DATA_DIR_ENV).as_deref(),
        )?;
        let mut child = command.spawn()?;
        let write_result = child
            .stdin
            .take()
            .ok_or_else(|| std::io::Error::other("installer stdin is unavailable"))?
            .write_all(script);
        if let Err(error) = write_result {
            let _ = child.wait();
            return Err(error);
        }
        let status = child.wait()?;
        Ok(std::process::Output {
            status,
            stdout: Vec::new(),
            stderr: Vec::new(),
        })
    })
}

fn update_installer_command(
    select_version: bool,
    restart_agents: bool,
    home: Option<&std::ffi::OsStr>,
) -> std::io::Result<std::process::Command> {
    use std::process::{Command, Stdio};

    let mut command = Command::new("bash");
    command
        .arg("-s")
        .arg("--")
        .current_dir("/")
        .env("USAGI_MANAGED_UPDATE", "1")
        .env_remove("BASH_ENV")
        .env_remove("ENV")
        .env_remove("USAGI_VERSION")
        .stdin(Stdio::piped())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    // The installer runs from /, but its lock, binary and daemon sync all
    // belong to the base the caller selected. The installed CLI applies the
    // inherited runtime mode to that base when locating the daemon.
    if let Some(home) = home
        && !home.is_empty()
        && Path::new(home).is_relative()
    {
        command.env(DATA_DIR_ENV, std::path::absolute(home)?);
    }
    if select_version {
        command.arg("--select-version");
    }
    if restart_agents {
        command.arg("--restart-agents");
    }
    Ok(command)
}

type InstallerLauncher<'a> = dyn FnMut(&[u8], bool) -> std::io::Result<std::process::Output> + 'a;

fn execute_self_update_with(
    request: &InstallerRequest,
    out: &mut dyn Write,
    err: &mut dyn Write,
    launch: &mut InstallerLauncher<'_>,
) -> std::io::Result<ExitCode> {
    let Some(script) = request.verified_script() else {
        writeln!(
            err,
            "self-update refused: embedded installer identity is invalid"
        )?;
        return Ok(ExitCode::FAILURE);
    };
    let result = launch(script, request.select_version())?;
    out.write_all(&result.stdout)?;
    err.write_all(&result.stderr)?;
    Ok(exit_code(result.status.code().unwrap_or(1)))
}

// Claude `PreToolUse` フックの実 stdin を束ね、純粋な判定 usecase に委ねる合成の縁。
// deny は終了コードではなく stdout の JSON payload で伝えるため、常に成功終了する。
#[coverage(off)] // coverage: reason=composition owner=root-cli expires=2027-01-31 tests=denies_a_tool_targeting_the_parent_repo
fn guard_workspace(out: &mut dyn Write) -> std::io::Result<ExitCode> {
    let stdin = std::io::stdin();
    usagi_cli::cli::hooks::guard_workspace::evaluate(&mut stdin.lock(), out)?;
    Ok(ExitCode::SUCCESS)
}

// Agent CLI を OS sandbox の中で fail-closed 起動する合成の縁。実 platform / daemon-issued policy の再検証と
// exec を束ね、純粋な起動計画は `usagi_core::usecase::claude_sandbox` に委ねる。backend 不在・未対応
// platform では無保護フォールバックせず、拒否理由を stderr へ書いて失敗終了する。
#[coverage(off)] // coverage: reason=real_io owner=root-cli expires=2027-01-31 tests=macos_wraps_claude_with_a_write_confining_profile
fn claude_sandbox(
    mode: SandboxMode,
    agent: Option<&str>,
    policy: LauncherPolicyInputs,
    command: Vec<String>,
    err: &mut dyn Write,
) -> std::io::Result<ExitCode> {
    // 未知の selector で起動を通さない。grant の根拠が失われた launch は、
    // program 名から別 provider の state を貰ってしまうため fail closed にする。
    let agent = match agent.map(resolve_launch_agent) {
        Some(Ok(agent)) => Some(agent),
        Some(Err(())) => {
            writeln!(err, "claude-sandbox: 未知の agent selector です")?;
            return Ok(ExitCode::FAILURE);
        }
        None => None,
    };
    let platform = if cfg!(target_os = "macos") {
        Platform::MacOs
    } else if cfg!(target_os = "linux") {
        Platform::Linux
    } else {
        Platform::Unsupported
    };
    if let Err(reason) = validate_launcher_policy_inputs(&policy) {
        writeln!(err, "claude-sandbox: {reason:?}")?;
        return Ok(ExitCode::FAILURE);
    }
    // Whether a HOME inventory is needed is exactly "does this launch get a
    // `~/.<config>` prefix", so it must be decided by the same resolution the
    // grant itself uses, so a provider that never receives a prefix is not
    // refused for an unknown `$HOME`.
    let linux_home_entries = if platform == Platform::Linux
        && claude_sandbox::granted_config_prefix(agent, command.first().map_or("", String::as_str))
            .is_some()
    {
        let Some(home) = policy.home.as_deref() else {
            writeln!(
                err,
                "claude-sandbox: Linux HOME entry inventory がありません"
            )?;
            return Ok(ExitCode::FAILURE);
        };
        if let Ok(entries) = linux_home_entry_inventory(home) {
            Some(entries)
        } else {
            writeln!(
                err,
                "claude-sandbox: Linux HOME entry inventory を取得できません"
            )?;
            return Ok(ExitCode::FAILURE);
        }
    } else {
        None
    };
    let request = SandboxRequest {
        platform,
        mode,
        protected_root: policy.protected_root,
        backend: policy.backend,
        launch_roots: policy.writable_roots,
        read_only_roots: policy.read_only_roots,
        deny_read_roots: policy.deny_read_roots,
        tmpdir: policy.tmpdir,
        home: policy.home,
        linux_home_entries,
        cache_dir: policy.cache_dir,
        agent,
        // E2E テスト専用 seam。release ビルドでは `cfg!(debug_assertions)` が false になるため、
        // 配布バイナリはこの環境変数を見ても拘束を外さない。
        passthrough: claude_sandbox::passthrough_requested(
            cfg!(debug_assertions),
            std::env::var(claude_sandbox::PASSTHROUGH_ENVIRONMENT_VARIABLE)
                .ok()
                .as_deref(),
        ),
        command,
    };
    match claude_sandbox::plan(&request) {
        SandboxPlan::Launch { program, argv } => exec_sandbox(&program, &argv, err),
        SandboxPlan::Reject { reason } => {
            writeln!(err, "claude-sandbox: {reason}")?;
            Ok(ExitCode::FAILURE)
        }
    }
}

fn linux_home_entry_inventory(home: &Path) -> std::io::Result<Vec<PathBuf>> {
    let mut entries = Vec::new();
    for entry in std::fs::read_dir(home)? {
        let entry = entry?;
        // Never bind-mount through a symlink (including dangling symlinks) in `$HOME`.
        if entry.file_type()?.is_symlink() {
            continue;
        }
        entries.push(entry.path());
    }
    entries.sort();
    Ok(entries)
}

/// selector を provider へ解決する。closed vocabulary に無い token は拒否する。
fn resolve_launch_agent(token: &str) -> Result<usagi_core::domain::settings::DefaultModel, ()> {
    usagi_core::domain::settings::DefaultModel::from_selector(token).ok_or(())
}

/// launcher が exec 直前に検証する policy path 一式。同じ `Option<PathBuf>` が並ぶため、
/// 位置引数ではなく名前付きで渡す（順序を取り違えても型では気づけない）。
#[derive(Default)]
struct LauncherPolicyInputs {
    protected_root: Option<PathBuf>,
    backend: Option<PathBuf>,
    tmpdir: Option<PathBuf>,
    home: Option<PathBuf>,
    cache_dir: Option<PathBuf>,
    writable_roots: Vec<PathBuf>,
    read_only_roots: Vec<PathBuf>,
    deny_read_roots: Vec<PathBuf>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LauncherPolicyError {
    Backend,
    ProtectedRoot,
    WritableRoot,
    ReadOnlyRoot,
    DenyReadRoot,
}

fn validate_launcher_policy_inputs(
    policy: &LauncherPolicyInputs,
) -> Result<(), LauncherPolicyError> {
    let LauncherPolicyInputs {
        protected_root,
        backend,
        tmpdir,
        home,
        cache_dir,
        writable_roots,
        read_only_roots,
        deny_read_roots,
    } = policy;
    let (protected_root, backend, tmpdir, home, cache_dir) = (
        protected_root.as_deref(),
        backend.as_deref(),
        tmpdir.as_deref(),
        home.as_deref(),
        cache_dir.as_deref(),
    );
    if let Some(backend) = backend {
        if !backend.is_absolute() {
            return Err(LauncherPolicyError::Backend);
        }
        let metadata =
            std::fs::symlink_metadata(backend).map_err(|_| LauncherPolicyError::Backend)?;
        if !metadata.file_type().is_file() {
            return Err(LauncherPolicyError::Backend);
        }
        if backend.canonicalize().ok().as_deref() != Some(backend) {
            return Err(LauncherPolicyError::Backend);
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if metadata.permissions().mode() & 0o111 == 0 {
                return Err(LauncherPolicyError::Backend);
            }
        }
    }
    for &protected_root in protected_root.as_slice() {
        validate_launcher_path(protected_root, LauncherPolicyError::ProtectedRoot, false)?;
    }
    for root in writable_roots {
        validate_launcher_path(root, LauncherPolicyError::WritableRoot, true)?;
    }
    for root in read_only_roots {
        validate_launcher_path(root, LauncherPolicyError::ReadOnlyRoot, true)?;
    }
    for root in deny_read_roots {
        validate_launcher_path(root, LauncherPolicyError::DenyReadRoot, false)?;
    }
    for root in [tmpdir, home, cache_dir].into_iter().flatten() {
        validate_launcher_path(root, LauncherPolicyError::WritableRoot, false)?;
    }
    Ok(())
}

fn validate_launcher_path(
    path: &Path,
    error: LauncherPolicyError,
    allow_file: bool,
) -> Result<(), LauncherPolicyError> {
    if !path.is_absolute() || path == Path::new("/") {
        return Err(error);
    }
    let metadata = std::fs::symlink_metadata(path).map_err(|_| error)?;
    if !(metadata.file_type().is_dir() || allow_file && metadata.file_type().is_file()) {
        return Err(error);
    }
    if path.canonicalize().ok().as_deref() != Some(path) {
        return Err(error);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: `geteuid` takes no pointers and merely reads the process's effective UID.
        if metadata.uid() != unsafe { libc::geteuid() } {
            return Err(error);
        }
    }
    Ok(())
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

const fn doctor_exit_code(healthy: bool) -> ExitCode {
    if healthy {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

#[derive(Debug, PartialEq, Eq)]
struct McpCallerClaim {
    credential: String,
    store_root: Option<PathBuf>,
    memory_root: Option<PathBuf>,
    is_root: Option<bool>,
}

fn non_empty_string_field(body: &serde_json::Value, key: &str) -> Option<String> {
    let value = body.get(key)?.as_str()?;
    (!value.is_empty()).then_some(value.to_owned())
}

fn resolve_mcp_child_claim(
    reply: Result<DaemonReply, ClientError>,
) -> Result<Option<McpCallerClaim>, String> {
    match reply {
        Ok(DaemonReply::Ok(body)) => match non_empty_string_field(&body, "credential") {
            Some(credential) => Ok(Some(McpCallerClaim {
                credential,
                store_root: non_empty_string_field(&body, "store_root").map(PathBuf::from),
                memory_root: non_empty_string_field(&body, "memory_root").map(PathBuf::from),
                is_root: body.get("is_root").and_then(serde_json::Value::as_bool),
            })),
            None => Err("mcp claim failed: daemon did not issue a caller credential".to_owned()),
        },
        Ok(DaemonReply::Accepted { .. }) => {
            Err("mcp claim failed: daemon did not confirm caller credential".to_owned())
        }
        Err(ClientError::Protocol(error))
            if error.code == usagi_core::infrastructure::ipc::ErrorCode::OwnershipUnknown =>
        {
            Ok(None)
        }
        Err(error) => Err(format_client_error("mcp claim failed", &error)),
    }
}

fn workspace_id_from_list_reply(
    reply: &DaemonReply,
) -> Result<usagi_core::domain::id::WorkspaceId, String> {
    let DaemonReply::Ok(body) = reply else {
        return Err("daemon did not return a session list snapshot".to_owned());
    };
    let Some(raw) = non_empty_string_field(body, "workspace_id") else {
        return Err("daemon session list reply did not include workspace_id".to_owned());
    };
    usagi_core::domain::id::WorkspaceId::parse(&raw)
        .map_err(|_| "daemon returned an invalid workspace_id".to_owned())
}

fn format_session_list_human(body: &serde_json::Value) -> String {
    let Some(sessions) = body.get("sessions").and_then(serde_json::Value::as_array) else {
        return "(no sessions)".to_owned();
    };
    if sessions.is_empty() {
        return "(no sessions)".to_owned();
    }
    sessions
        .iter()
        .map(|item| {
            let name = item
                .get("name")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("<unnamed>");
            let lifecycle = item
                .get("lifecycle")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("unknown");
            let agent = item
                .get("agent_status")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("none");
            let keep_alive = item
                .get("keep_alive")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);
            let mut row = format!("{name}\t{lifecycle}\t{agent}");
            if let Some(role) = item
                .get("role_id")
                .and_then(serde_json::Value::as_str)
                .filter(|value| !value.is_empty())
            {
                row.push('\t');
                row.push_str(role);
            }
            if keep_alive {
                row.push_str("\tkeep-alive");
            }
            row
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn format_session_overview_human(body: &serde_json::Value) -> String {
    use usagi_core::domain::presentation_text::sanitize_presentation_line;
    use usagi_core::infrastructure::session_snapshot::SessionOverview;
    let Ok(overview) = serde_json::from_value::<SessionOverview>(body.clone()) else {
        return "Session overview unavailable".into();
    };
    let mut lines = vec!["SESSION\tLIFECYCLE\tAGENT\tCHANGED PATHS".to_owned()];
    let mut unavailable = 0;
    for row in &overview.sessions {
        let count = if let Some(files) = row.changed_files {
            files.to_string()
        } else {
            unavailable += 1;
            "unavailable".to_owned()
        };
        lines.push(format!(
            "{}\t{}\t{}\t{count}",
            sanitize_presentation_line(&row.name),
            serde_json::json!(row.lifecycle)
                .as_str()
                .expect("enum label"),
            serde_json::json!(row.agent_phase)
                .as_str()
                .expect("enum label"),
        ));
    }
    lines.push(format!(
        "Sessions: {}   Unavailable: {}   Overlapping paths (scanned): {}",
        overview.sessions.len(),
        unavailable,
        overview.overlaps.len()
    ));
    for (path, owners) in overview.overlaps {
        lines.push(format!(
            "{}\t{}",
            sanitize_presentation_line(&path),
            sanitize_presentation_line(&owners.join(", "))
        ));
    }
    lines.join("\n")
}

fn format_created_session_human(
    name: &str,
    operation_id: &str,
    revision: u64,
    body: &serde_json::Value,
) -> String {
    let mut line =
        format!("created session {name} (operation {operation_id}, revision {revision})");
    if let Some(source) = body.get("source")
        && let (Some(kind), Some(number)) = (
            source.get("kind").and_then(serde_json::Value::as_str),
            source.get("number").and_then(serde_json::Value::as_u64),
        )
    {
        use std::fmt::Write as _;
        let _ = write!(line, " [{kind}#{number}]");
        if let Some(url) = non_empty_string_field(source, "url") {
            line.push(' ');
            line.push_str(&url);
        }
    }
    line
}

fn format_daemon_reply(reply: &DaemonReply, format: usagi_cli::cli::DaemonOutputFormat) -> String {
    use usagi_cli::cli::DaemonOutputFormat;
    match reply {
        DaemonReply::Accepted {
            operation_id,
            revision,
            body,
        } => match format {
            DaemonOutputFormat::Json => {
                if body.as_object().is_some_and(|map| !map.is_empty()) {
                    body.to_string()
                } else {
                    serde_json::json!({
                        "operation_id": operation_id,
                        "revision": revision,
                    })
                    .to_string()
                }
            }
            DaemonOutputFormat::Human
            | DaemonOutputFormat::SessionList
            | DaemonOutputFormat::SessionOverview => {
                if let Some(name) = non_empty_string_field(body, "created_session") {
                    format_created_session_human(&name, operation_id, *revision, body)
                } else {
                    format!("accepted operation {operation_id} (revision {revision})")
                }
            }
        },
        DaemonReply::Ok(value) => match format {
            DaemonOutputFormat::SessionList => format_session_list_human(value),
            DaemonOutputFormat::SessionOverview => format_session_overview_human(value),
            DaemonOutputFormat::Human | DaemonOutputFormat::Json => value.to_string(),
        },
    }
}

fn format_client_error(context: &str, error: &ClientError) -> String {
    match error {
        ClientError::Protocol(error) => {
            let code = serde_json::to_value(error.code)
                .expect("error code serializes")
                .as_str()
                .expect("error code serializes as a string")
                .to_owned();
            format!(
                "{context} [{code}; error_id={}]: {}",
                error.error_id, error.message
            )
        }
        ClientError::Unavailable(_) => {
            format!("{context} [unavailable]: daemon transport is unavailable")
        }
        ClientError::RolloverRequired(trigger) => format!(
            "{context} [busy; operation_id={}]: daemon build rollover is required; the current daemon remains running",
            trigger.operation_id.0
        ),
        ClientError::BuildIdentityUnavailable => format!(
            "{context} [unavailable]: exact daemon build identity is unavailable; the current daemon remains running"
        ),
        ClientError::Lifecycle(message) => {
            format!("{context} [unavailable]: {message}")
        }
        ClientError::BootstrapContended => format!(
            "{context} [busy]: another usagi process is establishing the daemon connection; try again"
        ),
    }
}

/// Resolve the same shared store for manual MCP and Memory history. Select the
/// closest registration before loading its lifecycle: an invalid child must
/// never grant access to its parent's Memory. Only a genuinely unregistered
/// path may fall back to repository-local storage in standalone MCP.
fn resolve_manual_memory_root(
    data_dir: &Path,
    workspace_root: &Path,
) -> std::io::Result<Option<PathBuf>> {
    use std::io::Error;
    use usagi_core::infrastructure::{store::lifecycle::DaemonLifecycleStore, workspace_state};

    let target = workspace_root.canonicalize()?;
    let owner =
        workspace_state::verified_owner(&data_dir.join("daemon"), &target).map_err(|error| {
            if error.is::<workspace_state::WorkspaceReplaced>() {
                Error::other(workspace_state::WorkspaceReplaced)
            } else {
                Error::other("Cannot verify Memory workspace registration. Check root.json.")
            }
        })?;
    let Some(owner) = owner else {
        return Ok(None);
    };
    let store = DaemonLifecycleStore::new(owner.dir());
    if store
        .state_path()
        .symlink_metadata()
        .is_ok_and(|meta| !meta.is_file())
    {
        return Err(Error::other(
            "Expected a regular workspace sessions.json file.",
        ));
    }
    let Ok(Some((repo_root, lifecycle))) = store.load_with_workspace() else {
        return Err(Error::other(
            "Cannot verify Memory workspace. Check sessions.json.",
        ));
    };
    if repo_root != owner.root() {
        return Err(Error::other(
            "Memory workspace mismatch between root.json and sessions.json.",
        ));
    }
    let primary = data_dir
        .join("agent-memory")
        .join(lifecycle.workspace_id.to_string());
    // An empty store created after an error would permanently suppress retries.
    usagi_core::infrastructure::store::memory::migrate_repo_memory_if_uninitialized(
        &repo_root, &primary,
    )
    .map_err(|_| {
        std::io::Error::other(
            "Memory migration failed. Check workspace and data directory access, then retry.",
        )
    })?;
    Ok(Some(primary))
}

// daemon bootstrap の trusted environment で sandbox backend を一度だけ探索する。macOS は既定パスの
// `sandbox-exec`、Linux は PATH 上の `bwrap` を canonical absolute path にする。Agent child は再探索しない。
#[coverage(off)] // coverage: reason=real_io owner=root-cli expires=2027-01-31 tests=a_missing_backend_is_rejected_on_each_supported_platform
pub(crate) fn resolve_sandbox_backend(platform: Platform) -> Option<PathBuf> {
    match platform {
        Platform::MacOs => {
            let path = PathBuf::from("/usr/bin/sandbox-exec");
            if is_executable_file(&path) {
                path.canonicalize().ok()
            } else {
                None
            }
        }
        Platform::Linux => {
            let paths = std::env::var_os("PATH")?;
            for directory in std::env::split_paths(&paths) {
                let candidate = directory.join("bwrap");
                if is_executable_file(&candidate) {
                    return candidate.canonicalize().ok();
                }
            }
            None
        }
        Platform::Unsupported => None,
    }
}

// backend を現在のプロセスに置き換えて起動する。exec は成功時に戻らないため、戻った場合は
// 失敗であり、理由を stderr に書いて失敗終了する。unix 以外では plan() が既に拒否している。
#[cfg(unix)]
#[coverage(off)] // coverage: reason=real_io owner=root-cli expires=2027-01-31 tests=macos_wraps_claude_with_a_write_confining_profile
fn exec_sandbox(
    program: &std::path::Path,
    argv: &[String],
    err: &mut dyn Write,
) -> std::io::Result<ExitCode> {
    use std::os::unix::process::CommandExt;
    let error = std::process::Command::new(program).args(argv).exec();
    writeln!(
        err,
        "claude-sandbox: {} を exec できません: {error}",
        program.display()
    )?;
    Ok(ExitCode::FAILURE)
}

#[cfg(not(unix))]
#[coverage(off)] // coverage: reason=real_io owner=root-cli expires=2027-01-31 tests=unsupported_platform_never_launches_unprotected
fn exec_sandbox(
    _program: &std::path::Path,
    _argv: &[String],
    err: &mut dyn Write,
) -> std::io::Result<ExitCode> {
    writeln!(err, "claude-sandbox: OS sandbox は unix でのみ利用できます")?;
    Ok(ExitCode::FAILURE)
}

#[coverage(off)] // coverage: reason=composition owner=root-cli expires=2027-01-31 tests=cli_daemon_reply_contract_maps_stdout_stderr_and_exit_code
fn write_daemon_outcome(
    outcome: Result<DaemonReply, ClientError>,
    format: usagi_cli::cli::DaemonOutputFormat,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> std::io::Result<ExitCode> {
    match outcome {
        Ok(reply) => {
            writeln!(out, "{}", format_daemon_reply(&reply, format))?;
            Ok(ExitCode::SUCCESS)
        }
        Err(error) => {
            write_client_error(err, "daemon request failed", &error)?;
            Ok(ExitCode::FAILURE)
        }
    }
}

#[coverage(off)] // coverage: reason=composition owner=root-cli expires=2027-01-31 tests=cli_daemon_reply_contract_maps_stdout_stderr_and_exit_code
fn write_client_error(
    err: &mut dyn Write,
    context: &str,
    error: &ClientError,
) -> std::io::Result<()> {
    writeln!(err, "{}", format_client_error(context, error))
}

fn managed_update_sync_exit_code(
    outcome: daemon::ManagedUpdateSync,
    report_deferred: bool,
    queued: bool,
) -> ExitCode {
    // Older binaries embed an installer that treats every nonzero sync status
    // as an update failure. A new installer opts into the deferred status so
    // upgrades from those binaries can still succeed without restarting Agents.
    match (outcome, report_deferred, queued) {
        (daemon::ManagedUpdateSync::Deferred, true, true) => ExitCode::from(4),
        (daemon::ManagedUpdateSync::Deferred, true, false) => ExitCode::from(3),
        (daemon::ManagedUpdateSync::Complete | daemon::ManagedUpdateSync::Deferred, _, _) => {
            ExitCode::SUCCESS
        }
    }
}

fn exit_code(code: i32) -> ExitCode {
    ExitCode::from(u8::try_from(code).unwrap_or(1))
}

/// Render a failure that reached the process boundary, as the message the
/// caller wrote rather than as the Rust value carrying it.
///
/// Returning `io::Result` from `main` makes Rust print the error with `Debug`,
/// so a carefully written `io::Error::other("…")` reaches the terminal spelled
/// `Error: Custom { kind: Other, error: "…" }`. Every failing CLI path shares
/// that boundary, so the rendering belongs here rather than at each call site.
pub(crate) fn write_process_failure(err: &mut dyn Write, error: &std::io::Error) {
    // The message is all the operator can act on, and every failure this
    // boundary sees already carries one. Writing to a closed stderr cannot be
    // reported anywhere, so it is deliberately ignored.
    let _ = writeln!(err, "error: {error}");
}

/// Turn what [`dispatch`] returned into the status the process exits with,
/// reporting a failure on the way out.
///
/// Keeping this separate from `main` is what makes both arms testable: `main`
/// then holds only the real argv and stdio it binds.
pub(crate) fn process_outcome(result: std::io::Result<ExitCode>, err: &mut dyn Write) -> ExitCode {
    match result {
        Ok(code) => code,
        Err(error) => {
            write_process_failure(err, &error);
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::io::{self, Write};
    use std::path::PathBuf;

    use usagi_cli::cli::InstallerRequest;
    use usagi_core::infrastructure::ipc::{ClientError, DaemonReply};
    use usagi_core::infrastructure::ipc::{build_identity, build_rollover_trigger};

    use super::{
        ExitCode, LauncherPolicyError, LauncherPolicyInputs, McpDaemonRoute,
        execute_self_update_with, exit_code, linux_home_entry_inventory, mcp_daemon_route,
        process_outcome, resolve_launch_agent, update_installer_command,
        validate_launcher_policy_inputs, write_client_error, write_daemon_outcome,
    };

    struct BrokenWriter;

    #[test]
    fn pending_update_acknowledgement_preserves_older_installers() {
        use super::daemon::ManagedUpdateSync::{Complete, Deferred};
        for (outcome, report_deferred, queued, expected) in [
            (Complete, false, false, 0),
            (Complete, true, false, 0),
            (Complete, true, true, 0),
            (Deferred, false, false, 0),
            (Deferred, false, true, 0),
            (Deferred, true, false, 3),
            (Deferred, true, true, 4),
        ] {
            assert_eq!(
                super::managed_update_sync_exit_code(outcome, report_deferred, queued),
                ExitCode::from(expected)
            );
        }
    }

    #[test]
    fn the_launch_agent_selector_resolves_a_provider_or_fails_closed() {
        use usagi_core::domain::settings::DefaultModel;

        // The selector decides which provider's `$HOME` state this launch may
        // write, so it is resolved through the closed vocabulary rather than
        // trusted as text.
        assert_eq!(resolve_launch_agent("codex"), Ok(DefaultModel::OpenAi));
        assert_eq!(resolve_launch_agent("claude"), Ok(DefaultModel::Claude));
        // An unmodelled token yields no provider, and the caller refuses the
        // launch rather than falling back to a grant decided by the program.
        for token in ["", "gemini"] {
            assert_eq!(resolve_launch_agent(token), Err(()), "{token}");
        }
    }

    #[test]
    fn daemon_provisioned_mcp_attaches_while_manual_mcp_keeps_bootstrap_authority() {
        assert_eq!(mcp_daemon_route(None), McpDaemonRoute::Bootstrap);
        assert_eq!(
            mcp_daemon_route(Some(std::ffi::OsStr::new(""))),
            McpDaemonRoute::Bootstrap
        );
        assert_eq!(
            mcp_daemon_route(Some(std::ffi::OsStr::new("/workspace"))),
            McpDaemonRoute::Attached
        );
    }

    #[test]
    fn linux_home_inventory_is_sorted_and_reports_an_unreadable_source() {
        let home = tempfile::tempdir().unwrap();
        std::fs::write(home.path().join("z"), "z").unwrap();
        std::fs::create_dir(home.path().join("a")).unwrap();
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(home.path().join("z"), home.path().join(".claude.json"))
                .unwrap();
            std::os::unix::fs::symlink(
                home.path().join("nonexistent"),
                home.path().join(".gitconfig"),
            )
            .unwrap();
        }
        assert_eq!(
            linux_home_entry_inventory(home.path()).unwrap(),
            [home.path().join("a"), home.path().join("z")]
        );
        assert!(linux_home_entry_inventory(&home.path().join("missing")).is_err());
    }

    #[test]
    fn launcher_policy_rejects_root_and_symlink_inputs() {
        let root = tempfile::tempdir().unwrap();
        let protected = root.path().canonicalize().unwrap();
        let inputs = |tmpdir: Option<&std::path::Path>, cache_dir: Option<&std::path::Path>| {
            LauncherPolicyInputs {
                protected_root: Some(protected.clone()),
                tmpdir: tmpdir.map(std::path::Path::to_path_buf),
                cache_dir: cache_dir.map(std::path::Path::to_path_buf),
                ..LauncherPolicyInputs::default()
            }
        };
        assert_eq!(
            validate_launcher_policy_inputs(&inputs(Some(std::path::Path::new("/")), None)),
            Err(LauncherPolicyError::WritableRoot)
        );
        assert_eq!(
            validate_launcher_policy_inputs(&LauncherPolicyInputs {
                protected_root: Some(PathBuf::from("/")),
                ..LauncherPolicyInputs::default()
            }),
            Err(LauncherPolicyError::ProtectedRoot)
        );
        assert_eq!(
            validate_launcher_policy_inputs(&inputs(
                Some(&protected.join("missing-writable-root")),
                None
            )),
            Err(LauncherPolicyError::WritableRoot)
        );
        // 存在しない cache root も他の policy path と同じく拒否する。
        assert_eq!(
            validate_launcher_policy_inputs(&inputs(None, Some(&protected.join("missing-cache")))),
            Err(LauncherPolicyError::WritableRoot)
        );

        let backend = tempfile::NamedTempFile::new().unwrap();
        let backend_path = backend.path().canonicalize().unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&backend_path, std::fs::Permissions::from_mode(0o700))
                .unwrap();
        }
        // read-only carve-out も他の policy path と同様、未作成なら拒否する。
        assert_eq!(
            validate_launcher_policy_inputs(&LauncherPolicyInputs {
                protected_root: Some(protected.clone()),
                backend: Some(backend_path.clone()),
                tmpdir: Some(protected.clone()),
                home: Some(protected.clone()),
                cache_dir: Some(protected.clone()),
                writable_roots: vec![protected.clone()],
                read_only_roots: vec![protected.join("missing-read-only-root")],
                deny_read_roots: Vec::new(),
            }),
            Err(LauncherPolicyError::ReadOnlyRoot)
        );

        std::fs::create_dir(protected.join("read-only")).unwrap();
        std::fs::create_dir(protected.join("deny-read")).unwrap();
        std::fs::write(protected.join("read-only-file"), "existing").unwrap();
        std::fs::write(protected.join("writable-file"), "existing").unwrap();
        // deny-read root は存在しない path や通常ファイルを拒否する（directory のみ許可）。
        assert_eq!(
            validate_launcher_policy_inputs(&LauncherPolicyInputs {
                deny_read_roots: vec![protected.join("read-only-file").canonicalize().unwrap()],
                ..LauncherPolicyInputs::default()
            }),
            Err(LauncherPolicyError::DenyReadRoot)
        );
        // backend・tmpdir・home・cache・writable / read-only / deny-read path がすべて
        // 所有された canonical path なら受け入れる。
        assert_eq!(
            validate_launcher_policy_inputs(&LauncherPolicyInputs {
                protected_root: Some(protected.clone()),
                backend: Some(backend_path),
                tmpdir: Some(protected.clone()),
                home: Some(protected.clone()),
                cache_dir: Some(protected.clone()),
                writable_roots: vec![
                    protected.clone(),
                    protected.join("writable-file").canonicalize().unwrap(),
                ],
                read_only_roots: vec![
                    protected.join("read-only").canonicalize().unwrap(),
                    protected.join("read-only-file").canonicalize().unwrap(),
                ],
                deny_read_roots: vec![protected.join("deny-read").canonicalize().unwrap()],
            }),
            Ok(())
        );

        #[cfg(unix)]
        assert_eq!(
            validate_launcher_policy_inputs(&inputs(Some(std::path::Path::new("/usr")), None)),
            Err(LauncherPolicyError::WritableRoot)
        );
    }

    #[test]
    fn launcher_policy_rejects_unusable_sandbox_backends() {
        let root = tempfile::tempdir().unwrap();
        let protected = root.path().canonicalize().unwrap();
        let backend = tempfile::NamedTempFile::new().unwrap();
        let backend_path = backend.path().canonicalize().unwrap();
        let refused = |backend: PathBuf| {
            validate_launcher_policy_inputs(&LauncherPolicyInputs {
                protected_root: Some(protected.clone()),
                backend: Some(backend),
                ..LauncherPolicyInputs::default()
            })
        };
        // 存在しない / 相対 / directory / 実行 bit の無い file はいずれも拒否する。
        assert_eq!(
            refused(protected.join("missing-sandbox-backend")),
            Err(LauncherPolicyError::Backend)
        );
        assert_eq!(
            refused(PathBuf::from("Cargo.toml")),
            Err(LauncherPolicyError::Backend)
        );
        assert_eq!(
            refused(PathBuf::from("/usr")),
            Err(LauncherPolicyError::Backend)
        );
        assert_eq!(refused(backend_path), Err(LauncherPolicyError::Backend));
    }

    #[cfg(unix)]
    #[test]
    fn launcher_policy_rejects_direct_and_parent_symlink_aliases() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let protected_dir = tempfile::tempdir().unwrap();
        let protected = protected_dir.path().canonicalize().unwrap();
        let alias = protected.with_extension("alias");
        symlink(&protected, &alias).unwrap();
        assert_eq!(
            validate_launcher_policy_inputs(&LauncherPolicyInputs {
                protected_root: Some(protected.clone()),
                tmpdir: Some(alias.clone()),
                ..LauncherPolicyInputs::default()
            }),
            Err(LauncherPolicyError::WritableRoot)
        );
        std::fs::remove_file(alias).unwrap();

        let real_parent_dir = tempfile::tempdir().unwrap();
        let real_parent = real_parent_dir.path().canonicalize().unwrap();
        let parent_alias = real_parent.with_extension("parent-alias");
        symlink(&real_parent, &parent_alias).unwrap();
        let directory = real_parent.join("directory");
        std::fs::create_dir(&directory).unwrap();
        assert_eq!(
            validate_launcher_policy_inputs(&LauncherPolicyInputs {
                protected_root: Some(protected.clone()),
                tmpdir: Some(parent_alias.join("directory")),
                ..LauncherPolicyInputs::default()
            }),
            Err(LauncherPolicyError::WritableRoot)
        );
        let executable = real_parent.join("executable");
        std::fs::write(&executable, "fixture").unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(
            validate_launcher_policy_inputs(&LauncherPolicyInputs {
                protected_root: Some(protected),
                backend: Some(parent_alias.join("executable")),
                ..LauncherPolicyInputs::default()
            }),
            Err(LauncherPolicyError::Backend)
        );
        std::fs::remove_file(parent_alias).unwrap();
    }

    impl Write for BrokenWriter {
        fn write(&mut self, _buffer: &[u8]) -> io::Result<usize> {
            Err(io::Error::other("broken output"))
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn process_exit_codes_are_bounded_to_the_platform_representation() {
        assert_eq!(exit_code(0), std::process::ExitCode::SUCCESS);
        assert_eq!(exit_code(7), std::process::ExitCode::from(7));
        assert_eq!(exit_code(-1), std::process::ExitCode::from(1));
        assert_eq!(exit_code(256), std::process::ExitCode::from(1));
    }

    #[test]
    fn installer_identity_failure_has_zero_process_effects() {
        let directory = tempfile::tempdir().unwrap();
        let installed = directory.path().join("usagi");
        std::fs::write(&installed, b"old binary bytes").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&installed, std::fs::Permissions::from_mode(0o751)).unwrap();
        }
        let before = std::fs::read(&installed).unwrap();
        let before_mode = mode(&installed);

        for request in [
            InstallerRequest::new(b"complete installer", [0; 32], false),
            InstallerRequest::new(b"#!/bin/bash\ntrunc", [1; 32], true),
        ] {
            let launches = Cell::new(0);
            let mut out = Vec::new();
            let mut err = Vec::new();
            let mut launch = |_: &[u8], _: bool| {
                launches.set(launches.get() + 1);
                Ok(process_output(0, b"", b""))
            };
            launch(&[], false).unwrap();
            launches.set(0);
            let status =
                execute_self_update_with(&request, &mut out, &mut err, &mut launch).unwrap();

            assert_eq!(status, std::process::ExitCode::FAILURE);
            assert_eq!(launches.get(), 0);
            assert_eq!(out, [] as [u8; 0]);
            assert_eq!(
                String::from_utf8(err).unwrap(),
                "self-update refused: embedded installer identity is invalid\n"
            );
            assert_eq!(std::fs::read(&installed).unwrap(), before);
            assert_eq!(mode(&installed), before_mode);
        }
    }

    #[test]
    fn verified_installer_maps_process_output_and_io_failures() {
        let request = verified_installer_request();

        let mut out = Vec::new();
        let mut err = Vec::new();
        let status =
            execute_self_update_with(&request, &mut out, &mut err, &mut |script, selected| {
                assert_eq!(script, [] as [u8; 0]);
                assert!(selected);
                Ok(process_output(0, b"installed\n", b"warning\n"))
            })
            .unwrap();
        assert_eq!(status, std::process::ExitCode::SUCCESS);
        assert_eq!(out, b"installed\n");
        assert_eq!(err, b"warning\n");

        for code in [7_u8, 129, 130, 143] {
            let status = execute_self_update_with(
                &request,
                &mut Vec::new(),
                &mut Vec::new(),
                &mut |_, _| Ok(process_output(i32::from(code), b"", b"failed\n")),
            )
            .unwrap();
            assert_eq!(status, std::process::ExitCode::from(code));
        }

        let launch_error =
            execute_self_update_with(&request, &mut Vec::new(), &mut Vec::new(), &mut |_, _| {
                Err(io::Error::other("launch failed"))
            })
            .unwrap_err();
        assert_eq!(launch_error.to_string(), "launch failed");

        let output_error =
            execute_self_update_with(&request, &mut BrokenWriter, &mut Vec::new(), &mut |_, _| {
                Ok(process_output(0, b"output", b""))
            })
            .unwrap_err();
        assert_eq!(output_error.kind(), io::ErrorKind::Other);

        let stderr_error =
            execute_self_update_with(&request, &mut Vec::new(), &mut BrokenWriter, &mut |_, _| {
                Ok(process_output(0, b"", b"warning"))
            })
            .unwrap_err();
        assert_eq!(stderr_error.kind(), io::ErrorKind::Other);

        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            let status = execute_self_update_with(
                &request,
                &mut Vec::new(),
                &mut Vec::new(),
                &mut |_, _| {
                    Ok(std::process::Output {
                        status: std::process::ExitStatus::from_raw(9),
                        stdout: Vec::new(),
                        stderr: Vec::new(),
                    })
                },
            )
            .unwrap();
            assert_eq!(status, std::process::ExitCode::FAILURE);
        }

        let invalid = InstallerRequest::new(b"invalid", [0; 32], false);
        let launches = Cell::new(0);
        let mut launch = |_: &[u8], _: bool| {
            launches.set(launches.get() + 1);
            Ok(process_output(0, b"", b""))
        };
        launch(&[], false).unwrap();
        launches.set(0);
        let identity_error =
            execute_self_update_with(&invalid, &mut Vec::new(), &mut BrokenWriter, &mut launch)
                .unwrap_err();
        assert_eq!(identity_error.kind(), io::ErrorKind::Other);
        assert_eq!(launches.get(), 0);
    }

    #[test]
    fn managed_installer_environment_is_explicit_and_cwd_independent() {
        let command = update_installer_command(true, false, None).unwrap();
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            ["-s", "--", "--select-version"]
        );
        assert_eq!(command.get_current_dir(), Some(std::path::Path::new("/")));
        let environment = command
            .get_envs()
            .collect::<std::collections::BTreeMap<_, _>>();
        assert_eq!(
            environment.get(std::ffi::OsStr::new("USAGI_MANAGED_UPDATE")),
            Some(&Some(std::ffi::OsStr::new("1")))
        );
        for removed in ["BASH_ENV", "ENV", "USAGI_VERSION"] {
            assert_eq!(
                environment.get(std::ffi::OsStr::new(removed)),
                Some(&None),
                "{removed} must be cleared"
            );
        }
        let no_daemon = update_installer_command(false, false, None).unwrap();
        assert_eq!(no_daemon.get_args().collect::<Vec<_>>(), ["-s", "--"]);
        assert!(no_daemon.get_current_dir().is_some());
        let restart = update_installer_command(true, true, None).unwrap();
        assert_eq!(
            restart.get_args().collect::<Vec<_>>(),
            ["-s", "--", "--select-version", "--restart-agents"]
        );
    }

    #[test]
    fn managed_installer_anchors_only_relative_homes_before_changing_directory() {
        use std::ffi::OsStr;
        use usagi_core::infrastructure::paths::{DATA_DIR_ENV, RUNTIME_MODE_ENV};

        let relative = OsStr::new("usagi tools/local");
        let expected = std::env::current_dir().unwrap().join(relative);
        for home in [
            None,
            Some(OsStr::new("")),
            Some(OsStr::new("/tools/./usagi")),
            Some(relative),
        ] {
            let command = update_installer_command(false, true, home).unwrap();
            assert_eq!(
                command.get_args().collect::<Vec<_>>(),
                ["-s", "--", "--restart-agents"]
            );
            let environment = command
                .get_envs()
                .collect::<std::collections::BTreeMap<_, _>>();
            assert_eq!(
                environment.get(OsStr::new(DATA_DIR_ENV)).copied(),
                (home == Some(relative)).then_some(Some(expected.as_os_str()))
            );
            assert!(!environment.contains_key(OsStr::new(RUNTIME_MODE_ENV)));
        }
    }

    #[cfg(unix)]
    #[test]
    fn executable_file_check_requires_regular_file_with_execute_bit() {
        use std::os::unix::fs::PermissionsExt as _;

        let dir = tempfile::tempdir().expect("tempdir");
        assert!(!super::is_executable_file(&dir.path().join("missing")));
        assert!(!super::is_executable_file(dir.path()));

        let candidate = dir.path().join("bwrap");
        std::fs::write(&candidate, "#!/bin/sh\n").expect("write candidate");
        std::fs::set_permissions(&candidate, std::fs::Permissions::from_mode(0o644))
            .expect("chmod 0644");
        assert!(!super::is_executable_file(&candidate));

        std::fs::set_permissions(&candidate, std::fs::Permissions::from_mode(0o755))
            .expect("chmod 0755");
        assert!(super::is_executable_file(&candidate));
    }

    fn verified_installer_request() -> InstallerRequest {
        InstallerRequest::new(
            b"",
            [
                0xe3, 0xb0, 0xc4, 0x42, 0x98, 0xfc, 0x1c, 0x14, 0x9a, 0xfb, 0xf4, 0xc8, 0x99, 0x6f,
                0xb9, 0x24, 0x27, 0xae, 0x41, 0xe4, 0x64, 0x9b, 0x93, 0x4c, 0xa4, 0x95, 0x99, 0x1b,
                0x78, 0x52, 0xb8, 0x55,
            ],
            true,
        )
    }

    fn process_output(exit_code: i32, stdout: &[u8], stderr: &[u8]) -> std::process::Output {
        #[cfg(unix)]
        let status = {
            use std::os::unix::process::ExitStatusExt;
            std::process::ExitStatus::from_raw(exit_code << 8)
        };
        #[cfg(windows)]
        let status = {
            use std::os::windows::process::ExitStatusExt;
            std::process::ExitStatus::from_raw(exit_code as u32)
        };
        std::process::Output {
            status,
            stdout: stdout.to_vec(),
            stderr: stderr.to_vec(),
        }
    }

    fn mode(path: &std::path::Path) -> u32 {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::metadata(path).unwrap().permissions().mode()
        }
        #[cfg(not(unix))]
        {
            let _ = path;
            0
        }
    }

    #[test]
    fn accepted_reply_propagates_output_failure() {
        BrokenWriter.flush().unwrap();
        let result = write_daemon_outcome(
            Ok(DaemonReply::Accepted {
                operation_id: "operation".into(),
                revision: 1,
                body: serde_json::json!(null),
            }),
            usagi_cli::cli::DaemonOutputFormat::Human,
            &mut BrokenWriter,
            &mut Vec::new(),
        );

        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::Other);
    }

    #[test]
    fn ok_and_error_replies_render_stdout_and_stderr() {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let status = write_daemon_outcome(
            Ok(DaemonReply::Ok(serde_json::json!({"result": "done"}))),
            usagi_cli::cli::DaemonOutputFormat::Human,
            &mut out,
            &mut err,
        )
        .unwrap();
        assert_eq!(status, std::process::ExitCode::SUCCESS);
        assert_eq!(String::from_utf8(out).unwrap(), "{\"result\":\"done\"}\n");
        assert_eq!(err, [] as [u8; 0]);

        let mut out = Vec::new();
        let mut err = Vec::new();
        let status = write_daemon_outcome(
            Err(ClientError::Unavailable("offline".into())),
            usagi_cli::cli::DaemonOutputFormat::Human,
            &mut out,
            &mut err,
        )
        .unwrap();
        assert_eq!(status, std::process::ExitCode::FAILURE);
        assert_eq!(out, [] as [u8; 0]);
        assert_eq!(
            String::from_utf8(err).unwrap(),
            "daemon request failed [unavailable]: daemon transport is unavailable\n"
        );
    }

    #[test]
    fn build_identity_failures_render_typed_effect_free_messages() {
        let running = build_identity("1", "a", "test", "debug", &"a".repeat(64));
        let expected = build_identity("1", "b", "test", "debug", &"b".repeat(64));
        let trigger = build_rollover_trigger(&running, &expected, "local", false).unwrap();
        let mut rollover = Vec::new();
        write_client_error(
            &mut rollover,
            "replacement",
            &ClientError::RolloverRequired(trigger.clone()),
        )
        .unwrap();
        let rendered = String::from_utf8(rollover).unwrap();
        assert!(rendered.contains("[busy; operation_id="));
        assert!(rendered.contains(&trigger.operation_id.0));
        assert!(rendered.contains("current daemon remains running"));

        let mut unknown = Vec::new();
        write_client_error(
            &mut unknown,
            "replacement",
            &ClientError::BuildIdentityUnavailable,
        )
        .unwrap();
        assert_eq!(
            String::from_utf8(unknown).unwrap(),
            "replacement [unavailable]: exact daemon build identity is unavailable; the current daemon remains running\n"
        );
    }

    /// The two `[unavailable]` variants differ only here, and that difference is
    /// the whole reason a lifecycle failure carries its own words: a transport
    /// payload is whatever the OS said, while a `Lifecycle` message was written
    /// for the operator and has to survive to the terminal. `usagi update`
    /// reported "daemon transport is unavailable" for a daemon that was there
    /// and not answering, because its explanation travelled as the wrong one.
    #[test]
    fn a_lifecycle_failure_reaches_the_terminal_with_its_own_words() {
        let mut lifecycle = Vec::new();
        write_client_error(
            &mut lifecycle,
            "daemon synchronization refused",
            &ClientError::Lifecycle(
                "daemon owner is active but its endpoint is not ready; check `usagi daemon status`"
                    .to_owned(),
            ),
        )
        .unwrap();
        assert_eq!(
            String::from_utf8(lifecycle).unwrap(),
            "daemon synchronization refused [unavailable]: daemon owner is active but its endpoint is not ready; check `usagi daemon status`\n"
        );

        // The transport arm keeps its fixed line: its payload is an OS string,
        // not an explanation.
        let mut transport = Vec::new();
        write_client_error(
            &mut transport,
            "daemon synchronization refused",
            &ClientError::Unavailable("Connection refused (os error 61)".to_owned()),
        )
        .unwrap();
        assert_eq!(
            String::from_utf8(transport).unwrap(),
            "daemon synchronization refused [unavailable]: daemon transport is unavailable\n"
        );
    }

    /// The message the failing path wrote is what reaches the terminal. The
    /// `io::Error` carrying it — its `Debug` spelling, its `ErrorKind`, the
    /// escaping `Debug` adds — must not appear.
    #[test]
    fn a_process_failure_renders_as_its_message_and_not_as_a_rust_value() {
        let mut err = Vec::new();
        let code = process_outcome(
            Err(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                "refusing to stop the daemon: the daemon still owns 1 Agent runtime(s)",
            )),
            &mut err,
        );
        let rendered = String::from_utf8(err).unwrap();
        assert_eq!(
            rendered,
            "error: refusing to stop the daemon: the daemon still owns 1 Agent runtime(s)\n"
        );
        assert!(!rendered.contains("Custom"), "{rendered}");
        assert!(!rendered.contains("WouldBlock"), "{rendered}");
        assert!(!rendered.contains('\\'), "{rendered}");
        assert_eq!(format!("{code:?}"), format!("{:?}", ExitCode::FAILURE));
    }

    /// A successful dispatch keeps the exit code it chose and writes nothing to
    /// stderr, so a command that reports a refusal itself is not reported twice.
    #[test]
    fn a_successful_outcome_keeps_its_exit_code_and_stays_quiet() {
        let mut err = Vec::new();
        let code = process_outcome(Ok(exit_code(3)), &mut err);
        assert_eq!(err, [] as [u8; 0]);
        assert_eq!(format!("{code:?}"), format!("{:?}", exit_code(3)));
    }

    /// Bootstrap contention renders as busy-and-retryable, not as an absent
    /// daemon: the daemon may be running and healthy while another process is
    /// simply mid-connect.
    #[test]
    fn bootstrap_contention_renders_as_busy_rather_than_unavailable() {
        let mut contended = Vec::new();
        write_client_error(
            &mut contended,
            "session list",
            &ClientError::BootstrapContended,
        )
        .unwrap();
        let rendered = String::from_utf8(contended).unwrap();
        assert_eq!(
            rendered,
            "session list [busy]: another usagi process is establishing the daemon connection; try again\n"
        );
        assert!(!rendered.contains("unavailable"));
    }

    #[test]
    fn doctor_exit_code_and_mcp_child_claim_resolution_are_fail_closed() {
        use super::{McpCallerClaim, doctor_exit_code, resolve_mcp_child_claim};
        use usagi_core::infrastructure::ipc::{ErrorCode, ProtocolError};

        assert_eq!(doctor_exit_code(true), ExitCode::SUCCESS);
        assert_eq!(doctor_exit_code(false), ExitCode::FAILURE);

        let claimed = resolve_mcp_child_claim(Ok(DaemonReply::Ok(serde_json::json!({
            "credential": "secret-token",
            "store_root": "/tmp/store",
            "memory_root": "/tmp/memory",
            "is_root": true,
        }))))
        .unwrap();
        assert_eq!(
            claimed,
            Some(McpCallerClaim {
                credential: "secret-token".to_owned(),
                store_root: Some(PathBuf::from("/tmp/store")),
                memory_root: Some(PathBuf::from("/tmp/memory")),
                is_root: Some(true),
            })
        );

        let compat_claimed = resolve_mcp_child_claim(Ok(DaemonReply::Ok(serde_json::json!({
            "credential": "compat-token",
            "store_root": "/tmp/store",
        }))))
        .unwrap();
        assert_eq!(
            compat_claimed,
            Some(McpCallerClaim {
                credential: "compat-token".to_owned(),
                store_root: Some(PathBuf::from("/tmp/store")),
                memory_root: None,
                is_root: None,
            })
        );

        let missing_cred = resolve_mcp_child_claim(Ok(DaemonReply::Ok(serde_json::json!({
            "credential": "",
        }))));
        assert!(missing_cred.is_err());

        let accepted = resolve_mcp_child_claim(Ok(DaemonReply::Accepted {
            operation_id: "op-1".into(),
            revision: 1,
            body: serde_json::json!(null),
        }));
        assert!(accepted.is_err());

        let unowned = resolve_mcp_child_claim(Err(ClientError::Protocol(ProtocolError::new(
            ErrorCode::OwnershipUnknown,
            "unowned",
        ))))
        .unwrap();
        assert_eq!(unowned, None);

        let transport_err =
            resolve_mcp_child_claim(Err(ClientError::Unavailable("offline".to_owned())))
                .unwrap_err();
        assert_eq!(
            transport_err,
            "mcp claim failed [unavailable]: daemon transport is unavailable"
        );
        assert!(!transport_err.contains("Unavailable("));
    }

    #[test]
    fn format_client_error_covers_every_variant_without_debug_leaks() {
        use super::format_client_error;
        use usagi_core::infrastructure::ipc::{ErrorCode, ProtocolError};

        // format_client_error covers every ClientError variant without Debug leaks.
        assert!(
            format_client_error(
                "op",
                &ClientError::Protocol(ProtocolError::new(ErrorCode::InvalidArgument, "bad input"))
            )
            .contains("[invalid_argument;")
        );
        assert!(
            format_client_error("op", &ClientError::Unavailable("raw".into()))
                .contains("[unavailable]: daemon transport is unavailable")
        );
        let running = build_identity("1", "a", "test", "debug", &"a".repeat(64));
        let expected = build_identity("1", "b", "test", "debug", &"b".repeat(64));
        let trigger = build_rollover_trigger(&running, &expected, "local", false).unwrap();
        assert!(
            format_client_error("op", &ClientError::RolloverRequired(trigger))
                .contains("[busy; operation_id=")
        );
        assert!(
            format_client_error("op", &ClientError::BuildIdentityUnavailable)
                .contains("exact daemon build identity is unavailable")
        );
        assert_eq!(
            format_client_error("op", &ClientError::Lifecycle("stopped".into())),
            "op [unavailable]: stopped"
        );
        assert!(format_client_error("op", &ClientError::BootstrapContended).contains("[busy]:"));
    }

    #[test]
    fn session_overview_distinguishes_unavailable_counts_from_zero() {
        use usagi_cli::cli::DaemonOutputFormat;
        let body = serde_json::json!({
            "workspace_id": usagi_core::domain::id::WorkspaceId::new(),
            "revision": 2,
            "sessions": [
                {"name":"alpha", "lifecycle":"available", "agent_phase":"running", "changed_files":2},
                {"name":"beta", "lifecycle":"available", "agent_phase":"waiting", "changed_files":1},
                {"name":"gamma", "lifecycle":"failed", "agent_phase":"none", "changed_files":null},
                {"name":"delta", "lifecycle":"available", "agent_phase":"none", "changed_files":0}
            ],
            "overlaps": {"src/main.rs": ["alpha","beta"]}
        });
        let table = super::format_daemon_reply(
            &DaemonReply::Ok(body.clone()),
            DaemonOutputFormat::SessionOverview,
        );
        assert!(table.contains("alpha\tavailable\trunning\t2"));
        assert!(table.contains("gamma\tfailed\tnone\tunavailable"));
        assert!(table.contains("delta\tavailable\tnone\t0"));
        assert!(table.contains("Sessions: 4   Unavailable: 1   Overlapping paths (scanned): 1"));
        assert!(table.contains("src/main.rs\talpha, beta"));
        assert_eq!(
            super::format_daemon_reply(&DaemonReply::Ok(body.clone()), DaemonOutputFormat::Json),
            body.to_string()
        );
        assert_eq!(
            super::format_session_overview_human(&serde_json::Value::Null),
            "Session overview unavailable"
        );
    }

    #[test]
    fn format_daemon_reply_covers_human_list_and_json_modes() {
        use super::format_daemon_reply;
        use usagi_cli::cli::DaemonOutputFormat;

        // Human created_session formatting with and without source metadata.
        let created_with_source = DaemonReply::Accepted {
            operation_id: "op-1".into(),
            revision: 4,
            body: serde_json::json!({
                "created_session": "pr-42-fix",
                "source": {
                    "kind": "pr",
                    "number": 42,
                    "title": "Fix bug",
                    "url": "https://github.com/kkyosuke/usagi/pull/42"
                }
            }),
        };
        assert_eq!(
            format_daemon_reply(&created_with_source, DaemonOutputFormat::Human),
            "created session pr-42-fix (operation op-1, revision 4) [pr#42] https://github.com/kkyosuke/usagi/pull/42"
        );
        let created_plain = DaemonReply::Accepted {
            operation_id: "op-2".into(),
            revision: 5,
            body: serde_json::json!({
                "created_session": "alpha",
                "source": {"kind": "issue", "number": 7, "url": ""}
            }),
        };
        assert_eq!(
            format_daemon_reply(&created_plain, DaemonOutputFormat::Human),
            "created session alpha (operation op-2, revision 5) [issue#7]"
        );
        let created_no_source = DaemonReply::Accepted {
            operation_id: "op-2b".into(),
            revision: 6,
            body: serde_json::json!({"created_session": "plain"}),
        };
        assert_eq!(
            format_daemon_reply(&created_no_source, DaemonOutputFormat::Human),
            "created session plain (operation op-2b, revision 6)"
        );

        // Generic accepted reply keeps legacy human text; --json returns body or op/revision JSON.
        let accepted_empty = DaemonReply::Accepted {
            operation_id: "op-3".into(),
            revision: 9,
            body: serde_json::json!({}),
        };
        assert_eq!(
            format_daemon_reply(&accepted_empty, DaemonOutputFormat::Human),
            "accepted operation op-3 (revision 9)"
        );
        assert!(
            format_daemon_reply(&accepted_empty, DaemonOutputFormat::Json)
                .contains("\"operation_id\":\"op-3\"")
        );
        assert!(
            format_daemon_reply(&created_with_source, DaemonOutputFormat::Json)
                .contains("\"created_session\":\"pr-42-fix\"")
        );

        // Session list human formatting uses `DaemonReply::Ok` (matching `SessionAction::List`).
        assert_eq!(
            format_daemon_reply(
                &DaemonReply::Ok(serde_json::json!({})),
                DaemonOutputFormat::SessionList
            ),
            "(no sessions)"
        );
        let empty_list = DaemonReply::Ok(serde_json::json!({"sessions": []}));
        assert_eq!(
            format_daemon_reply(&empty_list, DaemonOutputFormat::SessionList),
            "(no sessions)"
        );
        let populated_list = DaemonReply::Ok(serde_json::json!({
            "sessions": [
                {
                    "name": "worker",
                    "lifecycle": "available",
                    "agent_status": "running",
                    "role_id": "implementer",
                    "keep_alive": true
                },
                {}
            ]
        }));
        let table = format_daemon_reply(&populated_list, DaemonOutputFormat::SessionList);
        assert_eq!(
            table,
            "worker\tavailable\trunning\timplementer\tkeep-alive\n<unnamed>\tunknown\tnone"
        );
        assert!(
            format_daemon_reply(&populated_list, DaemonOutputFormat::Json)
                .contains("\"implementer\"")
        );
        assert_eq!(
            format_daemon_reply(
                &DaemonReply::Ok(serde_json::json!({"ok": true})),
                DaemonOutputFormat::Human
            ),
            "{\"ok\":true}"
        );
    }

    #[test]
    fn workspace_id_from_list_reply_validates_snapshot() {
        use super::workspace_id_from_list_reply;
        use usagi_core::domain::id::WorkspaceId;

        let accepted_empty = DaemonReply::Accepted {
            operation_id: "op-3".into(),
            revision: 9,
            body: serde_json::json!({}),
        };
        let ws = WorkspaceId::new();
        assert_eq!(
            workspace_id_from_list_reply(&DaemonReply::Ok(
                serde_json::json!({"workspace_id": ws.to_string()})
            ))
            .unwrap(),
            ws
        );
        assert!(workspace_id_from_list_reply(&accepted_empty).is_err());
        assert!(workspace_id_from_list_reply(&DaemonReply::Ok(serde_json::json!({}))).is_err());
        assert!(
            workspace_id_from_list_reply(&DaemonReply::Ok(
                serde_json::json!({"workspace_id": "not-a-uuid"})
            ))
            .is_err()
        );
    }

    #[test]
    fn cli_request_policy_extends_budget_for_session_create() {
        use usagi_core::infrastructure::client::ClientPolicy;
        use usagi_core::infrastructure::ipc::{DaemonRequest, SessionAction};

        assert_eq!(
            super::cli_request_policy(&DaemonRequest::Session {
                action: SessionAction::Create,
                operation_id: "op".into(),
                payload: serde_json::json!({}),
            }),
            ClientPolicy::cli_session(SessionAction::Create)
        );
        assert_eq!(
            super::cli_request_policy(&DaemonRequest::Session {
                action: SessionAction::List,
                operation_id: "op".into(),
                payload: serde_json::json!({}),
            }),
            ClientPolicy::cli()
        );
        assert_eq!(
            super::cli_request_policy(&DaemonRequest::McpChildClaim),
            ClientPolicy::cli()
        );
    }

    #[test]
    fn resolve_manual_memory_root_maps_adopted_workspaces_deepest_prefix_and_migrates() {
        use usagi_core::domain::id::WorkspaceId;

        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("data");
        let parent_repo = tmp.path().join("mono");
        let nested_repo = parent_repo.join("packages/sub");
        let subdir = nested_repo.join("src");
        let outside = tmp.path().join("outside");
        std::fs::create_dir_all(&subdir).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::create_dir_all(nested_repo.join(".usagi/memory")).unwrap();
        std::fs::write(
            nested_repo.join(".usagi/memory/legacy.md"),
            "---\nname: legacy\ntitle: Legacy\ntype: project\ncreated_at: 2026-06-01T00:00:00Z\nupdated_at: 2026-06-01T00:00:00Z\n---\nbody\n",
        )
        .unwrap();

        let parent_id = WorkspaceId::new();
        let nested_id = WorkspaceId::new();
        for (id, path) in [(parent_id, &parent_repo), (nested_id, &nested_repo)] {
            let root = path.canonicalize().unwrap();
            let registration = usagi_core::infrastructure::workspace_state::resolve(
                &data_dir.join("daemon"),
                &root,
            )
            .unwrap();
            usagi_core::infrastructure::store::lifecycle::DaemonLifecycleStore::new(
                registration.dir(),
            )
            .initialize(
                &usagi_core::domain::session_lifecycle::WorkspaceLifecycleState::new(
                    id,
                    chrono::Utc::now(),
                ),
                &root,
            )
            .unwrap();
        }

        // A failed migration must never hand a writable empty store to manual MCP.
        let state = data_dir
            .join("agent-memory")
            .join(nested_id.to_string())
            .join(".usagi");
        let bad_lock = state.join(".lock");
        std::fs::create_dir_all(&bad_lock).unwrap();
        let err = super::resolve_manual_memory_root(&data_dir, &subdir).unwrap_err();
        assert!(err.to_string().contains("Memory migration failed"));
        assert!(!state.join("memory").exists());
        std::fs::remove_dir(bad_lock).unwrap();

        // Subdirectory inside nested workspace selects deepest prefix and migrates legacy repo memories once.
        let resolved_nested = super::resolve_manual_memory_root(&data_dir, &subdir)
            .unwrap()
            .unwrap();
        assert_eq!(
            resolved_nested,
            data_dir.join("agent-memory").join(nested_id.to_string())
        );
        assert!(resolved_nested.join(".usagi/memory/legacy.md").is_file());

        // Parent repo outside nested matches parent workspace.
        let resolved_parent = super::resolve_manual_memory_root(&data_dir, &parent_repo)
            .unwrap()
            .unwrap();
        assert_eq!(
            resolved_parent,
            data_dir.join("agent-memory").join(parent_id.to_string())
        );

        assert!(super::resolve_manual_memory_root(&data_dir, &tmp.path().join("missing")).is_err());

        // Unadopted directory returns None so standalone MCP stays on the directory root.
        assert_eq!(
            super::resolve_manual_memory_root(&data_dir, &outside).unwrap(),
            None
        );
    }

    #[test]
    fn resolve_manual_memory_root_refuses_a_replaced_project_before_migrating() {
        let tmp = tempfile::tempdir().unwrap();
        let data = tmp.path().join("data");
        let root = tmp.path().canonicalize().unwrap().join("project");
        std::fs::create_dir(&root).unwrap();
        usagi_core::infrastructure::workspace_state::resolve(&data.join("daemon"), &root).unwrap();
        std::fs::rename(&root, tmp.path().join("prior-project")).unwrap();
        std::fs::create_dir(&root).unwrap();
        let error = super::resolve_manual_memory_root(&data, &root).unwrap_err();
        assert!(error.to_string().contains("Open → Ctrl-X"));
        assert!(!data.join("agent-memory").exists());
    }

    #[test]
    fn resolve_manual_memory_root_refuses_unverifiable_child_lifecycle() {
        use usagi_core::domain::{id::WorkspaceId, session_lifecycle::WorkspaceLifecycleState};
        use usagi_core::infrastructure::{store::lifecycle::DaemonLifecycleStore, workspace_state};

        let tmp = tempfile::tempdir().unwrap();
        let data_dir = tmp.path().join("data");
        let daemon = data_dir.join("daemon");
        let parent = tmp.path().canonicalize().unwrap();
        let child = parent.join("nested");
        std::fs::create_dir(&child).unwrap();
        let outer = workspace_state::resolve(&daemon, &parent).unwrap();
        let inner = workspace_state::resolve(&daemon, &child).unwrap();
        let state = WorkspaceLifecycleState::new(WorkspaceId::new(), chrono::Utc::now());
        DaemonLifecycleStore::new(outer.dir())
            .initialize(&state, &parent)
            .unwrap();
        let store = DaemonLifecycleStore::new(inner.dir());
        let refused = || {
            super::resolve_manual_memory_root(&data_dir, &child)
                .unwrap_err()
                .to_string()
        };
        assert!(refused().contains("sessions.json"));
        std::fs::write(store.state_path(), "invalid").unwrap();
        assert!(refused().contains("sessions.json"));
        store.initialize(&state, &parent).unwrap();
        assert!(refused().contains("mismatch"));
        std::fs::remove_file(store.state_path()).unwrap();
        std::fs::create_dir(store.state_path()).unwrap();
        assert!(refused().contains("regular"));
        std::fs::remove_file(inner.dir().join("root.json")).unwrap();
        assert!(refused().contains("root.json"));
        assert!(!data_dir.join("agent-memory").exists());
    }
}
