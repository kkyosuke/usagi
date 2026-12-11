//! Antigravity-specific daemon provisioning and provider-native workspace files.

use std::{path::PathBuf, sync::Arc};

use usagi_core::{
    domain::{agent::EnvironmentVariableName, settings::DefaultModel},
    infrastructure::persistence::json_file,
    usecase::claude_sandbox::SandboxMode,
};
use usagi_daemon::infrastructure::unix_transport::ensure_private_dir_all;
use usagi_daemon::usecase::{
    agy::{AgyProvision, AgyProvisionFailure, AgyProvisioner},
    runtime::{ProvisionContext, SpawnProvision},
};

use super::{
    SandboxLauncherPaths, SandboxPolicyInputs, SharedUserEnvironment, Workspaces,
    agent_writable_roots, claude_sandbox, claude_sandbox_launcher, configured_environment,
    configured_mcp_tools, effective_role_instruction, insert_root_git_environment,
    launch_allowlist, launch_environment, launch_system_prompt, mcp_environment, paths,
    prompt_scope, sandbox_mode, session_git_policy, shell_quote, validate_claude_sandbox_policy,
    validate_isolated_sandbox_root, validate_owned_directory,
};

mod alias;
mod security;
#[cfg(test)]
pub(in crate::runtime::daemon) use alias::agy_workspace_alias_name;
pub(in crate::runtime::daemon) use alias::{
    agy_arguments_for_integration, publish_agy_workspace_alias,
};
#[cfg(test)]
pub(in crate::runtime::daemon) use security::agentapi_repair_mode;
pub(in crate::runtime::daemon) use security::prepare_agy_writable_paths;

/// Resolves the checkout, Antigravity workspace integration, prompt, environment, and outer
/// sandbox for the `agy` adapter.
pub(in crate::runtime::daemon) struct RootAgyProvisioner {
    pub(in crate::runtime::daemon) workspaces: Workspaces,
    pub(in crate::runtime::daemon) mcp_command: PathBuf,
    pub(in crate::runtime::daemon) data_home: paths::DataHome,
    pub(in crate::runtime::daemon) environment: Option<Arc<SharedUserEnvironment>>,
    pub(in crate::runtime::daemon) sandbox_backend: Option<PathBuf>,
    pub(in crate::runtime::daemon) sandbox_tmpdir: Option<PathBuf>,
    pub(in crate::runtime::daemon) sandbox_home: Option<PathBuf>,
    pub(in crate::runtime::daemon) sandbox_cache_dir: Option<PathBuf>,
    pub(in crate::runtime::daemon) sandbox_passthrough: bool,
}

#[coverage(off)] // coverage: reason=composition owner=daemon expires=2027-01-31 tests=production_role_prompt_contract_reaches_every_shipping_agent_argv
impl AgyProvisioner for RootAgyProvisioner {
    #[allow(clippy::too_many_lines)] // One path keeps AGY integration isolation, sandbox, prompt, and spawn arguments visibly atomic.
    fn provision(
        &mut self,
        context: &ProvisionContext,
    ) -> Result<AgyProvision, AgyProvisionFailure> {
        let (working_directory, workspace_root) =
            super::working_directories(&self.workspaces, context)
                .map_err(|()| AgyProvisionFailure::MaterializationFailed)?;
        let mode = sandbox_mode(context);
        let role =
            effective_role_instruction(&self.workspaces, &self.data_home, &workspace_root, context)
                .map_err(|()| AgyProvisionFailure::MaterializationFailed)?;
        let tools = context
            .inject_mcp
            .then(|| configured_mcp_tools(&self.data_home.selected(), &workspace_root))
            .transpose()
            .map_err(|()| AgyProvisionFailure::MaterializationFailed)?;
        let user = configured_environment(self.environment.as_ref(), &workspace_root)
            .map_err(|_| AgyProvisionFailure::MaterializationFailed)?;
        let session_git = if mode == SandboxMode::Session {
            session_git_policy(&workspace_root, &working_directory)
                .map_err(|()| AgyProvisionFailure::MaterializationFailed)?
        } else {
            None
        };
        let mut sandbox_roots = agent_writable_roots(
            mode,
            &working_directory,
            session_git.as_ref(),
            self.sandbox_home.as_deref(),
            DefaultModel::Agy,
            &self.data_home,
            super::memory_workspace_for_tools(tools.as_ref(), context.scope.workspace_id),
        )
        .map_err(|_| AgyProvisionFailure::MaterializationFailed)?;
        sandbox_roots.extend(prepare_agy_writable_paths(self.sandbox_home.as_deref())?);
        sandbox_roots.sort();
        sandbox_roots.dedup();
        let mut read_only_roots = session_git.map_or_else(Vec::new, |p| p.read_only_roots);
        let policy = SandboxPolicyInputs {
            mode,
            agent: DefaultModel::Agy,
            workspace_root: &workspace_root,
            launch_roots: &sandbox_roots,
            tmpdir: self.sandbox_tmpdir.as_deref(),
            home: self.sandbox_home.as_deref(),
            cache_dir: self.sandbox_cache_dir.as_deref(),
            backend: self.sandbox_backend.as_deref(),
            passthrough: self.sandbox_passthrough,
            read_only_roots: &read_only_roots,
        };
        validate_claude_sandbox_policy(&policy)
            .map_err(|_| AgyProvisionFailure::MaterializationFailed)?;
        let (arguments, integration) = agy_workspace_arguments(
            &self.data_home,
            context.scope.workspace_id,
            &self.mcp_command,
            context.inject_mcp,
            self.sandbox_passthrough,
            &policy,
            &working_directory,
        )
        .map_err(|()| AgyProvisionFailure::MaterializationFailed)?;
        read_only_roots.extend(integration);
        let mut spawn = SpawnProvision::new(
            launch_environment(
                &user,
                mcp_environment(context, &self.data_home, &workspace_root)
                    .map_err(|()| AgyProvisionFailure::MaterializationFailed)?,
            ),
            arguments,
        );
        let protected_root = workspace_root
            .canonicalize()
            .map_err(|_| AgyProvisionFailure::MaterializationFailed)?;
        let launcher = claude_sandbox_launcher(
            &self.mcp_command,
            mode,
            DefaultModel::Agy,
            &protected_root,
            &SandboxLauncherPaths {
                backend: self.sandbox_backend.as_deref(),
                tmpdir: self.sandbox_tmpdir.as_deref(),
                home: self.sandbox_home.as_deref(),
                cache_dir: self.sandbox_cache_dir.as_deref(),
            },
            &sandbox_roots,
            &read_only_roots,
        )
        .map_err(|()| AgyProvisionFailure::MaterializationFailed)?;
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
        Ok(AgyProvision {
            working_directory,
            environment_allowlist: launch_allowlist(context, &user),
            spawn,
            system_prompt: launch_system_prompt(
                prompt_scope(mode),
                tools.as_ref().map(|tools| tools.families),
                role.as_ref()
                    .map(|(id, instructions)| (id, instructions.as_str())),
            ),
        })
    }
}

/// Materializes the integration outside the write surface and returns the
/// AGY arguments that add it to the managed launch, together with the
/// canonical integration root the sandbox must keep read-only.
pub(in crate::runtime::daemon) fn agy_workspace_arguments(
    data_home: &paths::DataHome,
    workspace: usagi_core::domain::id::WorkspaceId,
    command: &std::path::Path,
    enabled: bool,
    passthrough: bool,
    policy: &SandboxPolicyInputs<'_>,
    working_directory: &std::path::Path,
) -> Result<(Vec<String>, Option<PathBuf>), ()> {
    let target = agy_integration_root(data_home, workspace, enabled)?;
    if !passthrough {
        validate_isolated_sandbox_root(policy, &target).map_err(|_| ())?;
    }
    let integration = materialize_agy_workspace(data_home, workspace, command, enabled)?;
    let alias = publish_agy_workspace_alias(policy.workspace_root, &integration)?;
    agy_arguments_for_integration(working_directory, &alias, &integration)
}

fn agy_integration_root(
    data_home: &paths::DataHome,
    workspace: usagi_core::domain::id::WorkspaceId,
    inject_mcp: bool,
) -> Result<PathBuf, ()> {
    let selected = data_home.selected().canonicalize().map_err(|_| ())?;
    let integration = selected
        .join("agent-integrations")
        .join(workspace.to_string())
        .join("agy");
    Ok(if inject_mcp {
        integration.join("workspace")
    } else {
        integration.join("prompt-only")
    })
}

/// Provider-native workspace configuration documents loaded by Antigravity CLI.
#[must_use]
pub(in crate::runtime::daemon) fn agy_workspace_documents(
    command: &str,
    inject_mcp: bool,
) -> (serde_json::Value, serde_json::Value) {
    let hook = |event: &str, phase: &str| {
        format!(
            "{} agent-phase {phase} --hook-event {event}",
            shell_quote(command)
        )
    };
    let mcp = if inject_mcp {
        serde_json::json!({
            "mcpServers": {
                "usagi": {
                    "command": command,
                    "args": ["mcp"]
                }
            }
        })
    } else {
        serde_json::json!({"mcpServers":{}})
    };
    let mut hooks = if inject_mcp {
        serde_json::json!({
            "usagi-runtime": {
                "PreInvocation": [{
                    "type": "command",
                    "command": hook("PreInvocation", "running"),
                    "timeout": 10
                }],
                "PreToolUse": [{
                    "matcher": "*",
                    "hooks": [{
                        "type": "command",
                        "command": hook("PreToolUse", "running"),
                        "timeout": 10
                    }]
                }],
                "PostToolUse": [{
                    "matcher": "*",
                    "hooks": [{
                        "type": "command",
                        "command": hook("PostToolUse", "waiting"),
                        "timeout": 10
                    }]
                }],
                "Stop": [{
                    "type": "command",
                    "command": hook("Stop", "ended"),
                    "timeout": 3
                }]
            }
        })
    } else {
        serde_json::json!({"usagi-runtime":{"PreInvocation":[]}})
    };
    hooks["usagi-runtime"]["PreInvocation"]
        .as_array_mut()
        .expect("literal PreInvocation is an array")
        .push(serde_json::json!({
            "type":"command",
            "command":format!("{} agy-system-prompt", shell_quote(command)),
            "timeout":3
        }));
    (mcp, hooks)
}

/// Writes usagi's dedicated Antigravity workspace configuration beneath daemon-private data and
/// returns the synthetic workspace root passed only to this managed launch.
/// The root is deliberately not a sandbox writable root, so the provider may
/// read but cannot persistently replace its hook or MCP command documents.
/// Use `.agents/` directly: AGY 1.2.0 does not discover workspace plugin folders.
#[coverage(off)] // coverage: reason=real_io owner=daemon expires=2027-01-31 tests=agy_workspace_documents_are_scoped_and_shell_safe
pub(in crate::runtime::daemon) fn materialize_agy_workspace(
    data_home: &paths::DataHome,
    workspace: usagi_core::domain::id::WorkspaceId,
    command: &std::path::Path,
    inject_mcp: bool,
) -> Result<PathBuf, ()> {
    let integration = agy_integration_root(data_home, workspace, inject_mcp)?;
    let plugin = integration.join(".agents");
    ensure_private_dir_all(&plugin).map_err(|_| ())?;
    validate_owned_directory(&plugin).map_err(|_| ())?;
    let command = command.to_str().ok_or(())?;
    let (mcp, hooks) = agy_workspace_documents(command, inject_mcp);
    for (name, value) in [("mcp_config.json", mcp), ("hooks.json", hooks)] {
        json_file::write_atomic(&plugin, &plugin.join(name), &value).map_err(|_| ())?;
    }
    let integration = integration.canonicalize().map_err(|_| ())?;
    validate_owned_directory(&integration).map_err(|_| ())?;
    Ok(integration)
}
