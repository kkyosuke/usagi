//! Product-specific Agent launch provisioning for the daemon composition.
//!
//! This module owns Antigravity/Codex/Claude argv, sandbox, environment, role, and MCP
//! materialization. Socket admission, runtime ownership, and background-worker
//! orchestration remain in the parent composition module.

use super::secure_path::{
    InvalidOwnedDirectory, tighten_owned_directories, validate_owned_directory, validate_owned_path,
};
use super::{
    AGENT_PHASE_HOOK_EVENTS, Arc, BTreeMap, BTreeSet, ClaudeProvision, ClaudeProvisionFailure,
    ClaudeProvisioner, CodexProvision, CodexProvisionFailure, CodexProvisioner, DefaultModel,
    EnvironmentVariableName, ErrorLog, McpToolFamilies, Output, OutputJournal, Path, PathBuf,
    PromptScope, ProvisionContext, SandboxLauncher, SandboxMode, SharedUserEnvironment,
    SpawnProvision, Storage, WorkspaceId, WorkspaceSettingsStore, Workspaces,
    claude_product_mcp_arguments, claude_sandbox, codex_product_mcp_arguments,
    launch_system_prompt, paths, scoped_settings_json, user_env,
};

use usagi_core::infrastructure::git::{join_repository, workspace_checkouts};

mod agy;
mod prompt_args;
mod session_git;
pub(super) use agy::RootAgyProvisioner;
#[cfg(test)]
pub(super) use agy::{
    agentapi_repair_mode, agy_arguments_for_integration, agy_workspace_alias_name,
    agy_workspace_arguments, agy_workspace_documents, materialize_agy_workspace,
    prepare_agy_writable_paths, publish_agy_workspace_alias,
};
#[cfg(test)]
pub(super) use prompt_args::{codex_developer_instructions_arguments, toml_basic_string};
pub(super) use prompt_args::{
    codex_system_prompt_arguments, insert_root_git_environment, shell_quote,
};
pub(super) use session_git::{SessionGitPolicy, session_git_policy};

#[coverage(off)] // coverage: reason=composition owner=daemon expires=2027-01-31 tests=production_role_prompt_contract_reaches_every_shipping_agent_argv
fn working_directories(
    workspaces: &Workspaces,
    context: &ProvisionContext,
) -> Result<(PathBuf, PathBuf), ()> {
    // The launch names its workspace, so the runtime that materializes it is the
    // one holding that identity. A daemon serving several workspaces would
    // otherwise provision every Agent from the workspace it was started in.
    let tenant = workspaces.workspace(context.scope.workspace_id).ok_or(())?;
    let runtime = tenant.runtime().lock().map_err(|_| ())?;
    let workspace_root = runtime.repository_root().to_path_buf();
    // A workspace-root launch has no session; its trusted cwd is the repository
    // root. A session launch resolves that session's worktree path.
    let working_directory = match context.scope.session_id {
        None => runtime
            .resolve_root_scope(context.scope.workspace_id, context.scope.worktree_id)
            .map_err(|_| ()),
        Some(session) => runtime
            .resolve_scope(
                context.scope.workspace_id,
                session,
                context.scope.worktree_id,
            )
            .map(|scope| scope.path)
            .map_err(|_| ()),
    }?;
    Ok((working_directory, workspace_root))
}

type LaunchRole = (
    usagi_core::domain::role::RoleId,
    String,
    usagi_core::domain::role::RoleEffort,
);

/// Apply only ephemeral per-launch overrides, independent of the user prompt.
pub(super) fn role_effort_arguments(
    provider: DefaultModel,
    role: Option<&LaunchRole>,
    context: &ProvisionContext,
) -> Vec<String> {
    let model = context
        .model
        .as_ref()
        .map(usagi_core::domain::agent::ModelSelector::as_str);
    let Some(level) = role.and_then(|(_, _, effort)| effort.level(provider, model)) else {
        return Vec::new();
    };
    match provider {
        DefaultModel::Claude | DefaultModel::Agy => vec!["--effort".into(), level.into()],
        DefaultModel::OpenAi => {
            let mut args = vec!["-c".into(), format!(r#"model_reasoning_effort="{level}""#)];
            // Codex 0.178 treats an effort override on exec resume as an
            // override of the model as well. With no original selector we
            // cannot reconstruct the pair, so inherit both from the thread.
            if context.resume && context.mode == usagi_core::domain::agent::LaunchMode::Headless {
                let Some(model) = model else {
                    return Vec::new();
                };
                args.extend(["-m".into(), model.to_owned()]);
            }
            args
        }
    }
}

/// Loads the effective role catalog and resolves the launch role for `scope`,
/// logging actionable diagnostics on catalog or resolution errors.
pub(super) fn resolve_effective_role_from_catalog(
    data_home: &Path,
    workspace_root: &Path,
    assigned: Option<&usagi_core::domain::role::RoleId>,
    scope: usagi_core::domain::role::RoleScope,
) -> Result<Option<LaunchRole>, ()> {
    use usagi_core::domain::role::RoleScope;
    let catalog =
        usagi_core::infrastructure::role_catalog::load_effective(data_home, workspace_root)
            .map_err(|error| {
                let summary = error.safe_log_summary();
                ErrorLog::record_in(
                    data_home,
                    &format!("agent role catalog unavailable during pre-spawn setup: {summary}"),
                );
            })?;
    // Legacy managed sessions stay generic; root launches resolve the current root default.
    let selected = if scope == RoleScope::Session && assigned.is_none() {
        None
    } else {
        catalog.resolve(assigned, scope).map_err(|error| {
            ErrorLog::record_in(
                data_home,
                &format!("agent role resolution failed for scope {scope:?}: {error}"),
            );
        })?
    };
    Ok(selected.and_then(|id| {
        catalog
            .roles
            .get(&id)
            .map(|def| (id, def.instructions.clone(), def.effort.clone()))
    }))
}

/// Resolves safe role identity under the session lock, then reads instructions
/// from the workspace catalog without persisting them to snapshots or logs.
pub(super) fn effective_role_instruction(
    workspaces: &Workspaces,
    data_home: &paths::DataHome,
    workspace_root: &Path,
    context: &ProvisionContext,
) -> Result<Option<LaunchRole>, ()> {
    use usagi_core::domain::role::RoleScope;
    let (assigned, scope) = match context.scope.session_id {
        Some(session_id) => {
            let Some(bound) = workspaces.workspace(context.scope.workspace_id) else {
                return Err(());
            };
            let Ok(runtime) = bound.runtime().lock() else {
                return Err(());
            };
            let Ok(role) = runtime.session_role(session_id) else {
                return Err(());
            };
            (role, RoleScope::Session)
        }
        None => (None, RoleScope::Root),
    };
    resolve_effective_role_from_catalog(
        &data_home.selected(),
        workspace_root,
        assigned.as_ref(),
        scope,
    )
}

#[coverage(off)] // coverage: reason=real_io owner=daemon expires=2027-01-31 tests=repairs_reused_codex_arg0_files_before_launch
pub(super) fn repair_agent_codex_arg0_permissions(sandbox_home: Option<&Path>) {
    // Repair only stale directory modes before the Agent owner mutex exists.
    // Codex performs the lock-aware deletion itself after startup.
    for agent in [DefaultModel::OpenAi] {
        if let Ok(roots) = root_agent_writable_roots(sandbox_home, agent) {
            for root in roots {
                if let Err(error) = repair_codex_arg0_permissions(&root) {
                    ErrorLog::record(&format!(
                        "could not repair Codex arg0 temp permissions: {:?}",
                        error.kind()
                    ));
                }
            }
        }
    }
}

/// The registry's bounded in-memory replay buffer already serves reconnect
/// within retention; a durable on-disk output journal is intentionally deferred
/// with daemon-crash PTY FD continuation (out of scope here).
pub(super) struct DiscardJournal;
#[coverage(off)] // coverage: reason=composition owner=daemon expires=2027-01-31 tests=production_dispatch_worker_complete_reaches_the_caller_inbox
impl OutputJournal for DiscardJournal {
    fn append(&mut self, _output: &Output) -> Result<(), ()> {
        Ok(())
    }
}

/// Resolves the checkout path for a launch scope through the single managed
/// session writer, so agents never receive a client supplied path.
pub(super) struct RootCodexProvisioner {
    pub(super) codex_version: Arc<std::sync::Mutex<Option<[u32; 3]>>>,
    pub(super) workspaces: Workspaces,
    pub(super) mcp_command: PathBuf,
    pub(super) data_home: paths::DataHome,
    /// The provider this profile launches.
    pub(super) agent: DefaultModel,
    /// The configured environment injected into the Agent child. `None` in tests
    /// that exercise only the MCP wiring.
    pub(super) environment: Option<Arc<SharedUserEnvironment>>,
    pub(super) sandbox_backend: Option<PathBuf>,
    pub(super) sandbox_tmpdir: Option<PathBuf>,
    pub(super) sandbox_home: Option<PathBuf>,
    pub(super) sandbox_cache_dir: Option<PathBuf>,
    pub(super) sandbox_passthrough: bool,
}
#[coverage(off)] // coverage: reason=composition owner=daemon expires=2027-01-31 tests=a_root_codex_launch_stays_in_the_repository_and_uses_the_daemon_mcp
impl CodexProvisioner for RootCodexProvisioner {
    #[allow(clippy::too_many_lines)] // One path keeps Codex's sandbox, prompt, and spawn arguments visibly atomic.
    fn provision(
        &mut self,
        context: &ProvisionContext,
    ) -> Result<CodexProvision, CodexProvisionFailure> {
        let (working_directory, workspace_root) = working_directories(&self.workspaces, context)
            .map_err(|()| CodexProvisionFailure::MaterializationFailed)?;
        let mode = sandbox_mode(context);
        let role =
            effective_role_instruction(&self.workspaces, &self.data_home, &workspace_root, context)
                .map_err(|()| CodexProvisionFailure::MaterializationFailed)?;
        let tools = context
            .inject_mcp
            .then(|| configured_mcp_tools(&self.data_home.selected(), &workspace_root))
            .transpose()
            .map_err(|()| CodexProvisionFailure::MaterializationFailed)?;
        let cli_version = *self
            .codex_version
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut arguments = tools
            .as_ref()
            .map(|_| codex_integration_arguments(&self.mcp_command, cli_version))
            .transpose()
            .map_err(|()| CodexProvisionFailure::MaterializationFailed)?
            .unwrap_or_default();
        arguments.extend(role_effort_arguments(
            DefaultModel::OpenAi,
            role.as_ref(),
            context,
        ));
        arguments.extend(codex_system_prompt_arguments(
            mode,
            tools.as_ref().map(|tools| tools.families),
            role.as_ref()
                .map(|(id, instructions, _)| (id, instructions.as_str())),
        ));
        let user = configured_environment(self.environment.as_ref(), &workspace_root)
            .map_err(|_| CodexProvisionFailure::MaterializationFailed)?;
        let mut spawn = SpawnProvision::new(
            launch_environment(
                &user,
                mcp_environment(context, &self.data_home, &workspace_root)
                    .map_err(|()| CodexProvisionFailure::MaterializationFailed)?,
            ),
            arguments,
        );
        let session_git = if mode == SandboxMode::Session {
            session_git_policy(&workspace_root, &working_directory)
                .map_err(|()| CodexProvisionFailure::MaterializationFailed)?
        } else {
            None
        };
        let sandbox_roots = agent_writable_roots(
            mode,
            &working_directory,
            session_git.as_ref(),
            self.sandbox_home.as_deref(),
            self.agent,
            &self.data_home,
            memory_workspace_for_tools(tools.as_ref(), context.scope.workspace_id),
            Some(&workspace_root),
        )
        .map_err(|_| CodexProvisionFailure::MaterializationFailed)?;
        let read_only_roots = session_git
            .as_ref()
            .map_or(&[][..], |policy| policy.read_only_roots.as_slice());
        validate_claude_sandbox_policy(&SandboxPolicyInputs {
            mode,
            agent: self.agent,
            workspace_root: &workspace_root,
            launch_roots: &sandbox_roots,
            tmpdir: self.sandbox_tmpdir.as_deref(),
            home: self.sandbox_home.as_deref(),
            cache_dir: self.sandbox_cache_dir.as_deref(),
            backend: self.sandbox_backend.as_deref(),
            passthrough: self.sandbox_passthrough,
            read_only_roots,
        })
        .map_err(|_| CodexProvisionFailure::MaterializationFailed)?;
        let protected_root = workspace_root
            .canonicalize()
            .map_err(|_| CodexProvisionFailure::MaterializationFailed)?;
        let deny_read_root = usagi_daemon::infrastructure::unix_transport::ensure_client_auth_dir(
            &self.data_home.selected(),
        )
        .map_err(|_| CodexProvisionFailure::MaterializationFailed)?;
        let launcher = claude_sandbox_launcher(
            &self.mcp_command,
            mode,
            self.agent,
            &protected_root,
            &SandboxLauncherPaths {
                backend: self.sandbox_backend.as_deref(),
                tmpdir: self.sandbox_tmpdir.as_deref(),
                home: self.sandbox_home.as_deref(),
                cache_dir: self.sandbox_cache_dir.as_deref(),
                deny_read_root: Some(&deny_read_root),
            },
            &sandbox_roots,
            read_only_roots,
        )
        .map_err(|()| CodexProvisionFailure::MaterializationFailed)?;
        spawn.set_sandbox_launcher(launcher);
        if mode == SandboxMode::Root {
            insert_root_git_environment(&mut spawn);
        }
        if self.sandbox_passthrough {
            spawn.insert_daemon_environment(
                EnvironmentVariableName::new(claude_sandbox::PASSTHROUGH_ENVIRONMENT_VARIABLE)
                    .expect("literal environment variable name is valid"),
                "1".to_owned(),
            );
        }
        Ok(CodexProvision {
            cli_version,
            working_directory,
            environment_allowlist: launch_allowlist(context, &user),
            spawn,
        })
    }
}

pub(super) fn memory_workspace_for_tools(
    tools: Option<&ConfiguredMcpTools>,
    workspace: WorkspaceId,
) -> Option<WorkspaceId> {
    tools
        .is_some_and(|configured| configured.families.memory)
        .then_some(workspace)
}

#[allow(clippy::too_many_arguments)] // Sandbox root computation requires explicit mode, git, home, agent, data_home, workspace, and repo_root inputs.
pub(super) fn agent_writable_roots(
    mode: SandboxMode,
    working_directory: &Path,
    session_git: Option<&SessionGitPolicy>,
    sandbox_home: Option<&Path>,
    agent: DefaultModel,
    data_home: &paths::DataHome,
    memory_workspace: Option<WorkspaceId>,
    repo_root: Option<&Path>,
) -> Result<Vec<PathBuf>, ClaudeSandboxPolicyError> {
    let mut roots = if mode == SandboxMode::Root {
        root_agent_writable_roots(sandbox_home, agent)?
    } else {
        let mut roots = claude_writable_roots(mode, working_directory);
        roots.extend(
            session_git
                .into_iter()
                .flat_map(|policy| policy.writable_roots.iter().cloned()),
        );
        roots
    };
    if let Some(workspace) = memory_workspace {
        roots.push(root_memory_store_root(data_home, workspace, repo_root)?);
    }
    roots.sort();
    roots.dedup();
    Ok(roots)
}

/// Ensure the launched agent's private state directory exists before a root
/// sandbox starts. Linux `--bind-try` cannot make a missing bind source writable,
/// so the daemon creates and validates the provider-specific directory first.
#[coverage(off)] // coverage: reason=composition owner=daemon expires=2027-01-31 tests=root_scope_grants_only_the_state_directory_of_the_agent_it_launches
pub(super) fn root_agent_writable_roots(
    home: Option<&Path>,
    agent: DefaultModel,
) -> Result<Vec<PathBuf>, ClaudeSandboxPolicyError> {
    let Some(home) = home else {
        return Ok(Vec::new());
    };
    let state_directory = agent.state_directory();
    validate_owned_directory(home)?;
    let mut state = home.to_path_buf();
    // Some providers intentionally expose a nested state subtree. Validate
    // every ancestor before descending so a symlink cannot redirect creation.
    for segment in state_directory.split('/') {
        state.push(segment);
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt as _;
            builder.mode(0o700);
        }
        match builder.create(&state) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(_) => return Err(ClaudeSandboxPolicyError::InvalidWritableRoot),
        }
        validate_owned_directory(&state)?;
    }
    state
        .canonicalize()
        .map(|state| vec![state])
        .map_err(|_| ClaudeSandboxPolicyError::InvalidWritableRoot)
}

/// A root coordinator's reusable memory lives outside every Git checkout and
/// outside daemon control state. The MCP adapter adds `.usagi/memory` beneath
/// this synthetic store root, preserving the existing `MemoryStore` contract.
#[coverage(off)] // coverage: reason=real_io owner=daemon expires=2027-01-31 tests=production_root_memory_survives_without_dirtying_the_workspace
pub(super) fn root_memory_store_root(
    data_home: &paths::DataHome,
    workspace: WorkspaceId,
    repo_root: Option<&Path>,
) -> Result<PathBuf, ClaudeSandboxPolicyError> {
    let agent_memory = data_home.selected().join("agent-memory");
    let requested = agent_memory.join(workspace.to_string());
    // Earlier releases left this chain at the umask; narrow it before the exact check.
    tighten_owned_directories(&[
        agent_memory,
        requested.clone(),
        requested.join(".usagi"),
        requested.join(".usagi/memory"),
    ])
    .map_err(|_| ClaudeSandboxPolicyError::InvalidWritableRoot)?;
    if let Some(repo_root) = repo_root {
        usagi_core::infrastructure::store::memory::migrate_repo_memory_if_uninitialized(
            repo_root, &requested,
        )
        .map_err(|_| ClaudeSandboxPolicyError::InvalidWritableRoot)?;
    }
    usagi_daemon::infrastructure::unix_transport::ensure_private_dir_all(
        &requested.join(".usagi/memory"),
    )
    .map_err(|_| ClaudeSandboxPolicyError::InvalidWritableRoot)?;
    let root = requested
        .canonicalize()
        .map_err(|_| ClaudeSandboxPolicyError::InvalidWritableRoot)?;
    validate_owned_directory(&root)?;
    Ok(root)
}

/// Codex's arg0 janitor cannot open the `.lock` inside a directory left with no
/// owner permissions by an interrupted sandboxed cleanup. Repair only the mode
/// of owned, provider-named temp directories; Codex still owns lock validation
/// and deletion, so a live helper is never removed here.
pub(super) const CODEX_ARG0_REPAIR_LIMIT: usize = 4_096;

#[coverage(off)] // coverage: reason=real_io owner=daemon expires=2027-01-31 tests=repairs_reused_codex_arg0_files_before_launch
pub(super) fn repair_codex_arg0_permissions(state_root: &Path) -> std::io::Result<usize> {
    repair_codex_arg0_permissions_with_limit(state_root, CODEX_ARG0_REPAIR_LIMIT)
}

#[coverage(off)] // coverage: reason=real_io owner=daemon expires=2027-01-31 tests=repairs_reused_codex_arg0_files_before_launch
pub(super) fn repair_codex_arg0_permissions_with_limit(
    state_root: &Path,
    limit: usize,
) -> std::io::Result<usize> {
    #[cfg(not(unix))]
    {
        let _ = (state_root, limit);
        return Ok(0);
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};

        let arg0 = state_root.join("tmp/arg0");
        let metadata = match std::fs::symlink_metadata(&arg0) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(0),
            Err(error) => return Err(error),
        };
        // SAFETY: `geteuid` takes no pointers and merely reads the process's effective UID.
        let expected_uid = unsafe { libc::geteuid() };
        if !metadata.file_type().is_dir() || metadata.uid() != expected_uid {
            return Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "Codex arg0 root is not an owned directory",
            ));
        }
        if metadata.mode() & 0o700 != 0o700 {
            std::fs::set_permissions(&arg0, std::fs::Permissions::from_mode(0o700))?;
        }

        let mut repaired = 0;
        for (index, entry) in std::fs::read_dir(&arg0)?.enumerate() {
            if index == limit {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "Codex arg0 repair scan limit exceeded",
                ));
            }
            let entry = entry?;
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if !name.starts_with("codex-arg0") {
                continue;
            }
            let metadata = std::fs::symlink_metadata(entry.path())?;
            if !metadata.file_type().is_dir() || metadata.uid() != expected_uid {
                continue;
            }
            if metadata.mode() & 0o700 != 0o700 {
                std::fs::set_permissions(entry.path(), std::fs::Permissions::from_mode(0o700))?;
                repaired += 1;
            }
        }
        Ok(repaired)
    }
}

pub(super) struct RootClaudeProvisioner {
    pub(super) claude_version: Arc<std::sync::Mutex<Option<[u32; 3]>>>,
    pub(super) workspaces: Workspaces,
    pub(super) mcp_command: PathBuf,
    pub(super) data_home: paths::DataHome,
    /// この provisioner が起動する provider。state grant はこの値から決まる。
    pub(super) agent: DefaultModel,
    /// daemon bootstrap の trusted environment から一度だけ確定した backend。
    pub(super) sandbox_backend: Option<PathBuf>,
    /// daemon bootstrap の trusted environment から一度だけ確定した policy paths。
    pub(super) sandbox_tmpdir: Option<PathBuf>,
    pub(super) sandbox_home: Option<PathBuf>,
    /// daemon bootstrap の trusted environment から一度だけ確定した macOS の per-user cache root。
    pub(super) sandbox_cache_dir: Option<PathBuf>,
    /// The configured environment injected into the Agent child. `None` in tests
    /// that exercise only the sandbox and MCP wiring.
    pub(super) environment: Option<Arc<SharedUserEnvironment>>,
    /// E2E テスト専用 seam（[`claude_sandbox::passthrough_requested`]）。true のとき launcher の子へ
    /// 同じ opt-in を伝え、backend の無い環境でも live 起動経路を通す。release ビルドでは常に false。
    pub(super) sandbox_passthrough: bool,
}
#[coverage(off)] // coverage: reason=composition owner=daemon expires=2027-01-31 tests=a_root_claude_keeps_the_repository_read_only_and_gets_the_guard_hook
impl ClaudeProvisioner for RootClaudeProvisioner {
    #[allow(clippy::too_many_lines)] // One path keeps Claude's sandbox, hooks, prompt, and spawn arguments visibly atomic.
    fn provision(
        &mut self,
        context: &ProvisionContext,
    ) -> Result<ClaudeProvision, ClaudeProvisionFailure> {
        let (working_directory, workspace_root) = working_directories(&self.workspaces, context)
            .map_err(|()| ClaudeProvisionFailure::MaterializationFailed)?;
        // Claude は OS sandbox と `guard-workspace` の両方で fail-closed 起動する。
        let mode = sandbox_mode(context);
        let session_git = if mode == SandboxMode::Session {
            session_git_policy(&workspace_root, &working_directory)
                .map_err(|()| ClaudeProvisionFailure::InvalidSandboxPolicy)?
        } else {
            None
        };
        let tools = context
            .inject_mcp
            .then(|| configured_mcp_tools(&self.data_home.selected(), &workspace_root))
            .transpose()
            .map_err(|()| ClaudeProvisionFailure::MaterializationFailed)?;
        let mut launch_roots = claude_writable_roots(mode, &working_directory);
        if let Some(workspace) =
            memory_workspace_for_tools(tools.as_ref(), context.scope.workspace_id)
        {
            launch_roots.push(
                root_memory_store_root(&self.data_home, workspace, Some(&workspace_root))
                    .map_err(|_| ClaudeProvisionFailure::InvalidSandboxPolicy)?,
            );
        }
        launch_roots.extend(
            session_git
                .as_ref()
                .into_iter()
                .flat_map(|policy| policy.writable_roots.iter().cloned()),
        );
        let read_only_roots = session_git
            .as_ref()
            .map_or(&[][..], |policy| policy.read_only_roots.as_slice());
        let deny_read_root = usagi_daemon::infrastructure::unix_transport::ensure_client_auth_dir(
            &self.data_home.selected(),
        )
        .map_err(|_| ClaudeProvisionFailure::InvalidSandboxPolicy)?;
        let paths = SandboxLauncherPaths {
            backend: self.sandbox_backend.as_deref(),
            tmpdir: self.sandbox_tmpdir.as_deref(),
            home: self.sandbox_home.as_deref(),
            cache_dir: self.sandbox_cache_dir.as_deref(),
            deny_read_root: Some(&deny_read_root),
        };
        validate_claude_sandbox_policy(&SandboxPolicyInputs {
            mode,
            agent: self.agent,
            workspace_root: &workspace_root,
            launch_roots: &launch_roots,
            tmpdir: paths.tmpdir,
            home: paths.home,
            cache_dir: paths.cache_dir,
            backend: paths.backend,
            passthrough: self.sandbox_passthrough,
            read_only_roots,
        })
        .map_err(|_| ClaudeProvisionFailure::InvalidSandboxPolicy)?;
        let sandbox_roots = launch_roots
            .iter()
            .map(|root| root.canonicalize())
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| ClaudeProvisionFailure::InvalidSandboxPolicy)?;
        let protected_root = workspace_root
            .canonicalize()
            .map_err(|_| ClaudeProvisionFailure::InvalidSandboxPolicy)?;
        let sandbox_launcher = claude_sandbox_launcher(
            &self.mcp_command,
            mode,
            self.agent,
            &protected_root,
            &paths,
            &sandbox_roots,
            read_only_roots,
        )
        .map_err(|()| ClaudeProvisionFailure::MaterializationFailed)?;
        let role =
            effective_role_instruction(&self.workspaces, &self.data_home, &workspace_root, context)
                .map_err(|()| ClaudeProvisionFailure::MaterializationFailed)?;
        let mut arguments = tools
            .as_ref()
            .map(|_| claude_mcp_arguments(&self.mcp_command))
            .transpose()
            .map_err(|()| ClaudeProvisionFailure::MaterializationFailed)?
            .unwrap_or_default();
        let version = *self
            .claude_version
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        arguments.extend(
            claude_settings_arguments(&self.mcp_command, version)
                .map_err(|()| ClaudeProvisionFailure::MaterializationFailed)?,
        );
        arguments.extend(usagi_daemon::usecase::claude::snapshot_arguments(
            context.resume,
            version,
        ));
        arguments.extend(role_effort_arguments(
            DefaultModel::Claude,
            role.as_ref(),
            context,
        ));
        arguments.extend(claude_system_prompt_arguments(
            mode,
            tools.as_ref().map(|tools| tools.families),
            role.as_ref()
                .map(|(id, instructions, _)| (id, instructions.as_str())),
        ));
        let user = configured_environment(self.environment.as_ref(), &workspace_root)
            .map_err(|_| ClaudeProvisionFailure::MaterializationFailed)?;
        let mut spawn = SpawnProvision::new(
            launch_environment(
                &user,
                mcp_environment(context, &self.data_home, &workspace_root)
                    .map_err(|()| ClaudeProvisionFailure::MaterializationFailed)?,
            ),
            arguments,
        );
        spawn.set_sandbox_launcher(sandbox_launcher);
        if mode == SandboxMode::Root {
            insert_root_git_environment(&mut spawn);
        }
        if self.sandbox_passthrough {
            spawn.insert_daemon_environment(
                EnvironmentVariableName::new(claude_sandbox::PASSTHROUGH_ENVIRONMENT_VARIABLE)
                    .expect("literal environment variable name is valid"),
                "1".to_owned(),
            );
        }
        Ok(ClaudeProvision {
            working_directory,
            environment_allowlist: launch_allowlist(context, &user),
            spawn,
        })
    }
}

/// A launch without a managed session is the workspace-root coordinator; every
/// other launch is confined to its session worktree.
pub(super) fn sandbox_mode(context: &ProvisionContext) -> SandboxMode {
    if context.scope.session_id.is_some() {
        SandboxMode::Session
    } else {
        SandboxMode::Root
    }
}

/// The launch-specific writable roots handed to `usagi claude-sandbox`.
pub(super) fn claude_writable_roots(mode: SandboxMode, working_directory: &Path) -> Vec<PathBuf> {
    if mode == SandboxMode::Session {
        vec![working_directory.to_path_buf()]
    } else {
        Vec::new()
    }
}

/// Resolve the optional Git administrative authority for a managed workspace.
pub(super) fn session_git_common_dir(workspace_root: &Path) -> Result<Option<PathBuf>, ()> {
    match std::fs::symlink_metadata(workspace_root.join(".git")) {
        Ok(_) => git_common_dir(workspace_root).map(Some),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(_) => Err(()),
    }
}

#[coverage(off)] // coverage: reason=real_io owner=daemon expires=2027-01-31 tests=claude_sandbox_e2e
pub(super) fn read_git_indirection(
    path: &Path,
    prefix: Option<&str>,
    relative_to: &Path,
) -> Result<PathBuf, ()> {
    let metadata = std::fs::symlink_metadata(path).map_err(|_| ())?;
    if !metadata.file_type().is_file() || metadata.len() > 16 * 1024 {
        return Err(());
    }
    let value = std::fs::read_to_string(path).map_err(|_| ())?;
    let value = value.trim();
    let value = match prefix {
        Some(prefix) => value
            .strip_prefix(prefix)
            .map(str::trim)
            .filter(|value| !value.is_empty()),
        None => (!value.is_empty()).then_some(value),
    }
    .ok_or(())?;
    let path = PathBuf::from(value);
    let path = if path.is_absolute() {
        path
    } else {
        relative_to.join(path)
    };
    path.canonicalize().map_err(|_| ())
}

/// A linked worktree may keep its Git common directory outside the checkout.
/// The root sandbox's host-wide writable areas must never cover that directory;
/// otherwise a read-only checkout would still leave refs/index authority writable.
///
/// `program` names the agent CLI this launch execs, so the check covers the same
/// `$HOME` state root the launcher will grant it.
#[coverage(off)] // coverage: reason=real_io owner=daemon expires=2027-01-31 tests=root_scope_keeps_checkout_and_git_common_dir_byte_identical
pub(super) fn validate_root_git_common_dir_policy(
    workspace_root: &Path,
    agent: DefaultModel,
    tmpdir: Option<&Path>,
    home: Option<&Path>,
    cache_dir: Option<&Path>,
) -> Result<(), ()> {
    let commons = root_git_common_dirs(workspace_root)?;
    if commons.is_empty() {
        return Ok(());
    }
    let mut writable = vec![PathBuf::from("/tmp"), PathBuf::from("/var/tmp")];
    writable.extend(tmpdir.map(Path::to_path_buf));
    if let Some(home) = home {
        writable.push(home.join(agent.state_directory()));
        if agent.global_config_prefix().is_some_and(|prefix| {
            let prefix = home.join(prefix);
            commons
                .iter()
                .any(|common| lexical_prefix_overlaps_path(&prefix, common))
        }) {
            return Err(());
        }
        if cfg!(target_os = "macos") {
            writable.push(home.join("Library/Keychains"));
        }
    }
    if cfg!(target_os = "macos") {
        writable.extend([
            PathBuf::from("/Library/Keychains"),
            PathBuf::from("/private/var/db/mds"),
        ]);
        writable.extend(cache_dir.map(claude_sandbox::macos_mds_cache_root));
    }
    let overlaps = writable.into_iter().any(|root| {
        let root = root.canonicalize().unwrap_or(root);
        commons
            .iter()
            .any(|common| common.starts_with(&root) || root.starts_with(common))
    });
    (!overlaps).then_some(()).ok_or(())
}

/// Every Git common directory a root launch must keep out of its writable
/// areas: the workspace's own, or one per checkout of a Multi-Repo workspace.
///
/// The checkout set is the shared workspace enumeration widened by the linked
/// worktrees it skips for session effects. A linked worktree is the one checkout
/// whose common directory lives outside the read-only workspace, so leaving it
/// out would let a writable area hold the refs of a checkout this gate claims
/// to protect. A workspace that holds no checkout has no Git authority to
/// protect and yields nothing; a root that is not a directory is refused, and so
/// is a checkout whose common directory cannot be resolved.
///
/// The walk stops at each checkout it finds, so every contained checkout gets
/// the check a repository workspace root gets, and no more: a checkout nested
/// inside another one is not resolved, exactly as it is not below a root that
/// is itself a repository. A submodule keeps its Git directory under the
/// superproject's common directory, which is checked. The walk also leaves out
/// what is not workspace content a root Agent can reach as such: a symlinked
/// directory (a target inside the workspace is walked under its own path, and
/// one outside is not part of the read-only workspace tree), usagi's
/// state directory (session worktrees there share the common directories
/// already collected), and a directory this user cannot read (the Agent runs
/// as the same user and cannot read it either).
pub(super) fn root_git_common_dirs(workspace_root: &Path) -> Result<Vec<PathBuf>, ()> {
    if !workspace_root.is_dir() {
        return Err(());
    }
    let mut commons = Vec::new();
    for relative in workspace_checkouts(workspace_root).or(Err(()))? {
        let checkout = join_repository(workspace_root, &relative);
        commons.extend(session_git_common_dir(&checkout)?);
    }
    Ok(commons)
}

/// Whether the lexical file family beginning at `prefix` intersects `path`'s
/// subtree. Non-UTF-8 paths cannot be represented in the launcher argv and are
/// therefore treated as an overlap (fail closed).
pub(super) fn lexical_prefix_overlaps_path(prefix: &Path, path: &Path) -> bool {
    let Some((prefix_text, path_text)) = prefix.to_str().zip(path.to_str()) else {
        return true;
    };
    path_text.starts_with(prefix_text) || prefix.starts_with(path)
}

#[coverage(off)] // coverage: reason=real_io owner=daemon expires=2027-01-31 tests=root_scope_keeps_checkout_and_git_common_dir_byte_identical
pub(super) fn git_common_dir(workspace_root: &Path) -> Result<PathBuf, ()> {
    let marker = workspace_root.join(".git");
    let marker_path = marker.canonicalize().map_err(|_| ())?;
    let git_dir = if marker_path.is_dir() {
        marker_path
    } else {
        read_git_indirection(&marker_path, Some("gitdir:"), workspace_root)?
    };
    let common_marker = git_dir.join("commondir");
    if !common_marker.exists() {
        return Ok(git_dir);
    }
    read_git_indirection(&common_marker, None, &git_dir)
}

/// Policy paths are daemon-owned inputs.  Validate their identity before user
/// bindings (and therefore secrets) are resolved.  The launcher later receives
/// only these checked paths through argv and never consults its child environment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ClaudeSandboxPolicyError {
    MissingBackend,
    InvalidBackend,
    InvalidWritableRoot,
    ProtectedWorkspaceAncestor,
}

impl From<InvalidOwnedDirectory> for ClaudeSandboxPolicyError {
    fn from(_: InvalidOwnedDirectory) -> Self {
        Self::InvalidWritableRoot
    }
}

/// daemon が確定した、1 回の launch 分の sandbox policy 入力。
pub(super) struct SandboxPolicyInputs<'a> {
    pub(super) mode: SandboxMode,
    /// 起動する provider。root mode で launcher が足す `$HOME` 配下の state root
    /// （`~/.claude` / `~/.codex` / …）はこれで決まる。executable は provider の identity では
    /// ないため、program を根拠にしない。
    pub(super) agent: DefaultModel,
    pub(super) workspace_root: &'a Path,
    pub(super) launch_roots: &'a [PathBuf],
    pub(super) tmpdir: Option<&'a Path>,
    pub(super) home: Option<&'a Path>,
    /// macOS の per-user cache root。root mode の launcher はこの下の `mds`（Keychain 検索が
    /// 更新する MDS cache）を writable にするため、daemon 側も同じ root を検証する。
    pub(super) cache_dir: Option<&'a Path>,
    pub(super) backend: Option<&'a Path>,
    pub(super) passthrough: bool,
    /// writable provider state の内側を再び read-only にする、実在・検証済み file / directory。
    pub(super) read_only_roots: &'a [PathBuf],
}

/// launcher へ host path を渡す前に通す policy gate。writable root 集合・`$HOME` 配下の
/// state root・（root mode では）Git common dir を、保護対象 workspace と突き合わせる。
pub(super) fn validate_claude_sandbox_policy(
    policy: &SandboxPolicyInputs<'_>,
) -> Result<(), ClaudeSandboxPolicyError> {
    validate_claude_sandbox_policy_for_platform(policy, HOST_SANDBOX_PLATFORM)
}

#[allow(clippy::too_many_lines)] // One gate keeps every host path validation and overlap rule atomic.
pub(super) fn validate_claude_sandbox_policy_for_platform(
    policy: &SandboxPolicyInputs<'_>,
    platform: claude_sandbox::Platform,
) -> Result<(), ClaudeSandboxPolicyError> {
    let SandboxPolicyInputs {
        mode,
        agent,
        workspace_root,
        launch_roots,
        tmpdir,
        home,
        cache_dir,
        backend,
        passthrough,
        read_only_roots,
    } = *policy;
    if platform == claude_sandbox::Platform::Unsupported {
        return Err(ClaudeSandboxPolicyError::MissingBackend);
    }
    if passthrough {
        return Ok(());
    }
    let backend = backend.ok_or(ClaudeSandboxPolicyError::MissingBackend)?;
    validate_sandbox_backend(backend)?;
    if mode == SandboxMode::Root {
        validate_root_git_common_dir_policy(workspace_root, agent, tmpdir, home, cache_dir)
            // Git common dir が writable 領域に入っていれば、read-only な checkout でも
            // refs / index の権威は書けてしまう。保護対象が writable の中にある同じ誤りである。
            .map_err(|()| ClaudeSandboxPolicyError::ProtectedWorkspaceAncestor)?;
    }
    let protected_workspace = workspace_root
        .canonicalize()
        .map_err(|_| ClaudeSandboxPolicyError::InvalidWritableRoot)?;

    let mut roots = launch_roots.to_vec();
    if let Some(tmpdir) = tmpdir {
        roots.push(tmpdir.to_path_buf());
    }
    if let Some(cache_dir) = cache_dir {
        // 所有者と canonical 性は実在する cache root で確かめ、workspace との重なりは
        // launcher が実際に grant する `<cache>/mds` で判定する（この子はまだ存在しない
        // ことがあるので、存在を要求できるのは親だけである）。
        validate_owned_directory(cache_dir)?;
        let granted = claude_sandbox::macos_mds_cache_root(cache_dir);
        let granted = granted.canonicalize().unwrap_or(granted);
        if protected_workspace.starts_with(&granted)
            || (mode == SandboxMode::Root && granted.starts_with(&protected_workspace))
        {
            return Err(ClaudeSandboxPolicyError::ProtectedWorkspaceAncestor);
        }
    }
    if let Some(home) = home {
        validate_owned_directory(home)?;
        // State is a path subtree, whereas the global config is a lexical file
        // family (`~/.claude.json*`). Keep those overlap rules distinct.
        //
        // Both are resolved from the **provider**, exactly as the launcher
        // resolves the grant it will hand out, so this gate always checks the
        // directory that is actually made writable.
        {
            let granted = home.join(agent.state_directory());
            let granted = granted.canonicalize().unwrap_or(granted);
            if protected_workspace.starts_with(&granted)
                || (mode == SandboxMode::Root && granted.starts_with(&protected_workspace))
            {
                return Err(ClaudeSandboxPolicyError::ProtectedWorkspaceAncestor);
            }
        }
        if agent.global_config_prefix().is_some_and(|prefix| {
            let granted = home.join(prefix);
            let protected_in_family = lexical_prefix_overlaps_path(&granted, &protected_workspace);
            protected_in_family
                && (protected_workspace
                    .to_str()
                    .zip(granted.to_str())
                    .is_none_or(|(protected, granted)| protected.starts_with(granted))
                    || mode == SandboxMode::Root)
        }) {
            return Err(ClaudeSandboxPolicyError::ProtectedWorkspaceAncestor);
        }
        if platform == claude_sandbox::Platform::MacOs {
            let keychains = home.join("Library/Keychains");
            let keychains = keychains.canonicalize().unwrap_or(keychains);
            if protected_workspace.starts_with(&keychains)
                || (mode == SandboxMode::Root && keychains.starts_with(&protected_workspace))
            {
                return Err(ClaudeSandboxPolicyError::ProtectedWorkspaceAncestor);
            }
        }
    }
    for root in roots {
        validate_owned_path(&root, true)?;
        let Some(canonical) = root.canonicalize().ok().filter(|path| path == &root) else {
            return Err(ClaudeSandboxPolicyError::InvalidWritableRoot);
        };
        if protected_workspace.starts_with(&canonical)
            || (mode == SandboxMode::Root && canonical.starts_with(&protected_workspace))
        {
            return Err(ClaudeSandboxPolicyError::ProtectedWorkspaceAncestor);
        }
    }
    for root in read_only_roots {
        validate_owned_path(root, true)?;
        if root
            .canonicalize()
            .ok()
            .as_deref()
            .is_none_or(|canonical| canonical != root)
        {
            return Err(ClaudeSandboxPolicyError::InvalidWritableRoot);
        }
    }
    Ok(())
}

/// Materialization target が launcher の完全な write surface と重ならないことを確認する。
/// target 自体はまだ存在しなくてよく、呼び出し側はこの gate の後にだけ作成する。
pub(super) fn validate_isolated_sandbox_root(
    policy: &SandboxPolicyInputs<'_>,
    target: &Path,
) -> Result<(), ClaudeSandboxPolicyError> {
    if target.starts_with(policy.workspace_root) || policy.workspace_root.starts_with(target) {
        return Err(ClaudeSandboxPolicyError::ProtectedWorkspaceAncestor);
    }
    let request = claude_sandbox::SandboxRequest {
        platform: HOST_SANDBOX_PLATFORM,
        mode: policy.mode,
        protected_root: Some(policy.workspace_root.to_path_buf()),
        backend: None,
        launch_roots: policy.launch_roots.to_vec(),
        read_only_roots: policy.read_only_roots.to_vec(),
        deny_read_roots: Vec::new(),
        tmpdir: policy.tmpdir.map(Path::to_path_buf),
        home: policy.home.map(Path::to_path_buf),
        linux_home_entries: None,
        cache_dir: policy.cache_dir.map(Path::to_path_buf),
        passthrough: false,
        agent: Some(policy.agent),
        // The provider decides the grant; the program it execs follows from it,
        // so the two cannot be given different answers here.
        command: vec![policy.agent.command().to_owned()],
    };
    if claude_sandbox::writable_surface_overlaps(&request, target) {
        Err(ClaudeSandboxPolicyError::ProtectedWorkspaceAncestor)
    } else {
        Ok(())
    }
}

#[cfg(target_os = "macos")]
const HOST_SANDBOX_PLATFORM: claude_sandbox::Platform = claude_sandbox::Platform::MacOs;
#[cfg(target_os = "linux")]
const HOST_SANDBOX_PLATFORM: claude_sandbox::Platform = claude_sandbox::Platform::Linux;
#[cfg(not(any(target_os = "macos", target_os = "linux")))]
const HOST_SANDBOX_PLATFORM: claude_sandbox::Platform = claude_sandbox::Platform::Unsupported;

#[coverage(off)] // coverage: reason=real_io owner=daemon expires=2027-01-31 tests=root_scope_cold_starts_through_the_out_of_sandbox_broker
pub(super) fn validate_sandbox_backend(path: &Path) -> Result<(), ClaudeSandboxPolicyError> {
    if !path.is_absolute() || path == Path::new("/") {
        return Err(ClaudeSandboxPolicyError::InvalidBackend);
    }
    let metadata =
        std::fs::symlink_metadata(path).map_err(|_| ClaudeSandboxPolicyError::InvalidBackend)?;
    if !metadata.file_type().is_file() || path.canonicalize().ok().as_deref() != Some(path) {
        return Err(ClaudeSandboxPolicyError::InvalidBackend);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if metadata.permissions().mode() & 0o111 == 0 {
            return Err(ClaudeSandboxPolicyError::InvalidBackend);
        }
    }
    Ok(())
}

/// macOS の per-user cache root（`confstr(_CS_DARWIN_USER_CACHE_DIR)`）を canonical path で確定する。
///
/// Keychain 検索は Module Directory Service (MDS) の per-user cache（`<cache>/mds`）を更新するため、
/// root sandbox がここへ書けないと `SecKeychainSearchCreateFromAttributes` が失敗し、agent CLI は
/// Keychain の credential を読めないまま古い file 側 credential へ fallback して 401 で起動できない。
/// 値は `$TMPDIR` / `$HOME` と同じく daemon bootstrap の trusted environment で一度だけ確定し、
/// Agent child は再解決しない。macOS 以外には MDS が無いため `None` を返す。
#[coverage(off)] // coverage: reason=real_io owner=root-cli expires=2027-01-31 tests=root_policy_accepts_the_per_user_cache_root
pub(super) fn resolve_sandbox_cache_dir() -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        // confstr は終端 NUL を含む長さを返す。切り詰められた値は使わない（fail-closed）。
        let mut buffer = [0u8; 1024];
        // SAFETY: `buffer` is a valid writable stack array of `buffer.len()` bytes;
        // `confstr` writes at most `buffer.len()` bytes and returns the required length.
        let written = unsafe {
            libc::confstr(
                libc::_CS_DARWIN_USER_CACHE_DIR,
                buffer.as_mut_ptr().cast::<libc::c_char>(),
                buffer.len(),
            )
        };
        if written == 0 || written > buffer.len() {
            ErrorLog::record(
                "could not read the macOS per-user cache directory for the agent sandbox",
            );
            return None;
        }
        let Ok(text) = std::str::from_utf8(&buffer[..written - 1]) else {
            ErrorLog::record("the macOS per-user cache directory is not valid UTF-8");
            return None;
        };
        // ここが None のまま進むと、症状は「Keychain が読めず agent が 401 で起動できない」に
        // 戻る。原因が黙って消えないよう、解決できなかったことだけは残す。
        match PathBuf::from(text).canonicalize() {
            Ok(path) => Some(path),
            Err(error) => {
                ErrorLog::record(&format!(
                    "could not canonicalize the macOS per-user cache directory {text}: {error}"
                ));
                None
            }
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

/// The policy paths the daemon bootstrap resolved once from its trusted
/// environment. The launcher re-validates each of them before it execs, and the
/// Agent child's own `PATH` / `TMPDIR` / `HOME` never reach this decision.
#[derive(Default)]
pub(super) struct SandboxLauncherPaths<'a> {
    pub(super) backend: Option<&'a Path>,
    pub(super) tmpdir: Option<&'a Path>,
    pub(super) home: Option<&'a Path>,
    /// macOS の per-user cache root。`<cache>/mds` を writable にするために渡す。
    pub(super) cache_dir: Option<&'a Path>,
    pub(super) deny_read_root: Option<&'a Path>,
}

/// `usagi claude-sandbox --mode <mode> [--writable-root <path>]… [--read-only-root <path>]… --`,
/// the ephemeral
/// instruction that makes the spawned child the launcher instead of the bare
/// product.  Host paths stay out of the durable launch snapshot.
#[coverage(off)] // coverage: reason=composition owner=daemon expires=2027-01-31 tests=claude_sandbox_e2e
pub(super) fn claude_sandbox_launcher(
    usagi: &Path,
    mode: SandboxMode,
    agent: DefaultModel,
    protected_root: &Path,
    paths: &SandboxLauncherPaths<'_>,
    writable_roots: &[PathBuf],
    read_only_roots: &[PathBuf],
) -> Result<SandboxLauncher, ()> {
    let mut prefix = vec![
        "claude-sandbox".to_owned(),
        "--mode".to_owned(),
        mode.as_str().to_owned(),
        // Which `$HOME` state the launcher grants is decided by the provider,
        // not read off the argv.
        "--agent".to_owned(),
        agent.profile_id().to_owned(),
        "--protected-root".to_owned(),
        protected_root.to_str().ok_or(())?.to_owned(),
    ];
    for (flag, path) in [
        ("--backend", paths.backend),
        ("--tmpdir", paths.tmpdir),
        ("--cache-dir", paths.cache_dir),
        ("--home", paths.home),
        ("--deny-read-root", paths.deny_read_root),
    ] {
        if let Some(path) = path {
            prefix.push(flag.to_owned());
            prefix.push(path.to_str().ok_or(())?.to_owned());
        }
    }
    for root in writable_roots {
        prefix.push("--writable-root".to_owned());
        prefix.push(root.to_str().ok_or(())?.to_owned());
    }
    for root in read_only_roots {
        prefix.push("--read-only-root".to_owned());
        prefix.push(root.to_str().ok_or(())?.to_owned());
    }
    prefix.push("--".to_owned());
    Ok(SandboxLauncher {
        program: usagi.to_str().ok_or(())?.to_owned(),
        prefix,
    })
}

/// `--settings <json>`: the scoped hook wiring Claude loads for this launch.
/// The payload is passed inline so no host path or rendered product payload has
/// to be materialized on disk.
#[coverage(off)] // coverage: reason=composition owner=daemon expires=2027-01-31 tests=production_role_prompt_contract_reaches_every_shipping_agent_argv
pub(super) fn claude_settings_arguments(
    usagi: &Path,
    version: Option<[u32; 3]>,
) -> Result<Vec<String>, ()> {
    let usagi = usagi.to_str().ok_or(())?;
    Ok(vec![
        "--settings".to_owned(),
        scoped_settings_json(usagi, version),
    ])
}

/// The scope-specific system prompt passed as one opaque argv value. Unlike the
/// hook command payload, this never crosses a shell or JSON boundary.
pub(super) fn claude_system_prompt_arguments(
    mode: SandboxMode,
    mcp: Option<McpToolFamilies>,
    role: Option<(&usagi_core::domain::role::RoleId, &str)>,
) -> Vec<String> {
    claude_prompt_arguments(launch_system_prompt(prompt_scope(mode), mcp, role))
}

/// The prompt boundary a sandbox mode launches into.
pub(super) const fn prompt_scope(mode: SandboxMode) -> PromptScope {
    match mode {
        SandboxMode::Root => PromptScope::Root,
        SandboxMode::Session => PromptScope::Session,
    }
}

pub(super) fn claude_prompt_arguments(prompt: String) -> Vec<String> {
    vec!["--append-system-prompt".to_owned(), prompt]
}

/// The configured environment for a launch in `workspace_root`, or nothing when
/// no reader is wired (tests that exercise only the MCP / sandbox wiring).
#[coverage(off)] // coverage: reason=composition owner=daemon expires=2027-01-31 tests=production_agent_fixture_is_injected_without_cli_credentials
pub(super) fn configured_environment(
    environment: Option<&Arc<SharedUserEnvironment>>,
    workspace_root: &Path,
) -> Result<BTreeMap<String, String>, user_env::UserEnvironmentError> {
    environment.map_or_else(
        || Ok(BTreeMap::new()),
        |environment| environment.prepared(workspace_root),
    )
}

/// The durable allowlist for a launch: the MCP names plus the configured
/// variable names. Only names are durable — values and secrets stay in the
/// ephemeral spawn provision.
#[coverage(off)] // coverage: reason=composition owner=daemon expires=2027-01-31 tests=production_agent_fixture_is_injected_without_cli_credentials
pub(super) fn launch_allowlist(
    context: &ProvisionContext,
    user: &BTreeMap<String, String>,
) -> BTreeSet<EnvironmentVariableName> {
    let mut allowlist = mcp_environment_allowlist(context);
    allowlist.extend(user_env::allowlist(user));
    allowlist
}

/// The ephemeral spawn environment: the configured bindings first, then the
/// daemon's own MCP wiring, so a configured binding can never displace the
/// values that connect the child back to this daemon.
pub(super) fn launch_environment(
    user: &BTreeMap<String, String>,
    mcp: Vec<(EnvironmentVariableName, String)>,
) -> Vec<(EnvironmentVariableName, String)> {
    let mut environment = user_env::typed(user);
    environment.extend(mcp);
    environment
}

pub(super) fn mcp_environment_allowlist(
    context: &ProvisionContext,
) -> BTreeSet<EnvironmentVariableName> {
    if context.inject_mcp {
        [
            usagi_core::infrastructure::paths::DATA_DIR_ENV,
            usagi_core::infrastructure::paths::RUNTIME_MODE_ENV,
            usagi_core::infrastructure::paths::WORKSPACE_ROOT_ENV,
            usagi_core::infrastructure::paths::TRUST_ROOT_ENV,
        ]
        .into_iter()
        .map(|name| {
            EnvironmentVariableName::new(name).expect("literal environment variable name is valid")
        })
        .collect()
    } else {
        BTreeSet::new()
    }
}

/// The child's data-home half of the contract: it receives the mode-neutral
/// base plus the mode that selects the daemon's own directory below it, so
/// re-applying the mode lands it on the very directory the daemon is using.
/// Both values come from the one [`paths::DataHome`] pair, never from separate
/// derivations that could disagree.
#[coverage(off)] // coverage: reason=composition owner=daemon expires=2027-01-31 tests=production_agent_fixture_is_injected_without_cli_credentials
pub(super) fn mcp_environment(
    context: &ProvisionContext,
    data_home: &paths::DataHome,
    workspace_root: &Path,
) -> Result<Vec<(EnvironmentVariableName, String)>, ()> {
    context
        .inject_mcp
        .then(|| {
            let mut environment = vec![
                (
                    EnvironmentVariableName::new(usagi_core::infrastructure::paths::DATA_DIR_ENV)
                        .expect("literal environment variable name is valid"),
                    data_home.base().to_str().ok_or(())?.to_owned(),
                ),
                (
                    EnvironmentVariableName::new(
                        usagi_core::infrastructure::paths::RUNTIME_MODE_ENV,
                    )
                    .expect("literal environment variable name is valid"),
                    data_home.mode().as_env_value().to_owned(),
                ),
                (
                    EnvironmentVariableName::new(
                        usagi_core::infrastructure::paths::WORKSPACE_ROOT_ENV,
                    )
                    .expect("literal environment variable name is valid"),
                    workspace_root.to_str().ok_or(())?.to_owned(),
                ),
            ];
            if let Some(root) = std::env::var_os(paths::TRUST_ROOT_ENV) {
                environment.push((
                    EnvironmentVariableName::new(paths::TRUST_ROOT_ENV)
                        .expect("literal environment variable name is valid"),
                    root.into_string().map_err(|_| ())?,
                ));
            }
            Ok(environment)
        })
        .transpose()
        .map(Option::into_iter)
        .map(Iterator::flatten)
        .map(Iterator::collect)
}

/// Product-specific MCP and structured-hook launch arguments. They stay ephemeral in
/// [`SpawnProvision`] so the durable launch plan never stores configuration
/// paths or rendered product payloads.
#[coverage(off)] // coverage: reason=composition owner=daemon expires=2027-01-31 tests=production_role_prompt_contract_reaches_every_shipping_agent_argv
pub(super) fn codex_integration_arguments(
    command: &Path,
    version: Option<[u32; 3]>,
) -> Result<Vec<String>, ()> {
    let command = command.to_str().ok_or(())?;
    let mut arguments = codex_product_mcp_arguments(command);
    arguments.extend(["-c".into(), r"features.hooks = true".into()]);
    for (event, phase) in AGENT_PHASE_HOOK_EVENTS {
        // Interactive Codex runs with approval_policy=never inside usagi's
        // outer sandbox, so PermissionRequest cannot fire. Notification is a
        // Claude-only hook event. Do not advertise either as a Codex signal.
        if matches!(event, "Notification" | "PermissionRequest" | "StopFailure")
            || (event == "Interrupt" && version < Some([0, 150, 0]))
        {
            continue;
        }
        let phase_command = format!("{} agent-phase {}", shell_quote(command), phase.as_token());
        let phase_command = serde_json::to_string(&phase_command).map_err(|_| ())?;
        let timeout = if matches!(event, "SessionEnd" | "Interrupt") {
            3
        } else {
            10
        };
        // `agent-phase ready` consumes the same SessionStart payload and sends
        // both its current session ID and phase in one private request. This
        // keeps startup, resume, clear, and compact transitions ordered.
        let groups = format!(
            r#"[{{ hooks = [{{ type = "command", command = {phase_command}, timeout = {timeout} }}] }}]"#
        );
        arguments.extend(["-c".into(), format!("hooks.{event} = {groups}")]);
    }
    Ok(arguments)
}

#[coverage(off)] // coverage: reason=composition owner=daemon expires=2027-01-31 tests=production_disabled_family_leaves_both_the_registry_and_the_agent_prompt
pub(super) fn claude_mcp_arguments(command: &Path) -> Result<Vec<String>, ()> {
    let command = command.to_str().ok_or(())?;
    Ok(claude_product_mcp_arguments(command))
}

/// What the MCP server this launch injects will expose.
pub(super) struct ConfiguredMcpTools {
    pub(super) families: McpToolFamilies,
}

/// Resolve the effective MCP tool configuration for one launch.
///
/// This reads the settings; the rule that turns them into families lives in
/// `usagi-core` and is the same one `usagi mcp` builds its registry from, so the
/// prompt and `tools/list` cannot disagree.
///
/// What stays here is *which* configuration to read. The Global baseline is
/// overlaid with the **registered** workspace's `.usagi/settings.json`, because
/// that file is git-ignored and therefore exists only in the registered root,
/// never in a session worktree. Global settings live in the *selected* directory
/// — that is where `Storage::open_default` and the daemon's own
/// [`UserEnvironment`] write them — so this reads the same file those writers
/// own, not the mode-neutral base.
///
/// Unreadable settings fail the launch, exactly as they fail `usagi mcp` before
/// its serve loop starts. Falling back to the defaults here would launch an agent
/// whose prompt advertises tools its own MCP server could not register.
#[coverage(off)] // coverage: reason=composition owner=daemon expires=2027-01-31 tests=production_disabled_family_leaves_both_the_registry_and_the_agent_prompt
pub(super) fn configured_mcp_tools(
    selected_data_dir: &Path,
    workspace_root: &Path,
) -> Result<ConfiguredMcpTools, ()> {
    let resolve = || -> anyhow::Result<ConfiguredMcpTools> {
        let global = Storage::new(selected_data_dir).load_settings()?;
        let local = WorkspaceSettingsStore::new(workspace_root).load()?;
        let effective = global.with_local(&local);
        Ok(ConfiguredMcpTools {
            families: McpToolFamilies::from_settings(&effective),
        })
    };
    resolve().map_err(|error| {
        ErrorLog::record(&format!(
            "could not resolve MCP tool settings for {}: {error}",
            workspace_root.display()
        ));
    })
}
