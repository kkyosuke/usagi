//! Claude-specific launch adapter.
//!
//! Claude owns its CLI grammar and private config/MCP/hook materialization;
//! the common runtime owns the durable snapshot and PTY lifecycle boundary.

use std::{collections::BTreeSet, path::PathBuf};

use usagi_core::{
    domain::agent::{
        AgentCapability, AgentProfile, AgentProfileId, DurableLaunchSnapshot,
        EnvironmentVariableName, LaunchMode, LaunchPlan, LaunchRequest, LaunchValidationError,
        ProviderKind, ProviderResumePhase, ProviderResumeRef, ProviderResumeStatus,
    },
    domain::session_lifecycle::AGENT_PHASE_HOOK_EVENTS,
    domain::settings::DefaultModel,
    usecase::agent::{AgentProfileCatalog, validate_request, validate_snapshot},
};

use super::runtime::{
    AdapterError, AgentAdapter, ProvisionContext, ResolvedLaunch, SpawnProvision,
};

/// Bump whenever Claude's launch-time hooks, sandbox, argv, or config changes.
/// Revision 5 captures provider-owned conversation IDs from `SessionStart`
/// instead of assigning `--session-id` before spawn.
/// Revision 6 refreshes the prompt when resuming on supported Claude builds.
/// Revision 7 distinguishes interruption and API failures from normal completion.
/// Revision 8 supports role-specific reasoning effort.
pub const PROFILE_REVISION: u32 = 8;

/// Claude otherwise reuses the initial system prompt across explicit resumes,
/// even when the current role or the available tools have changed.
#[must_use]
pub fn snapshot_arguments(resume: bool, version: Option<[u32; 3]>) -> Vec<String> {
    if resume && version >= Some([2, 1, 257]) {
        vec!["--system-prompt-snapshot".into(), "off".into()]
    } else {
        Vec::new()
    }
}

/// Claude's product-private provisioning result.
///
/// Only the public plan inputs and common ephemeral [`SpawnProvision`] cross
/// the adapter boundary. Config paths, hook payloads, and secret values must
/// remain inside the provisioner implementation.
pub struct ClaudeProvision {
    pub working_directory: PathBuf,
    pub environment_allowlist: BTreeSet<EnvironmentVariableName>,
    pub spawn: SpawnProvision,
}

/// Typed pre-spawn failures from the Claude provisioning boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaudeProvisionFailure {
    ExecutableUnavailable,
    MaterializationFailed,
    InvalidSandboxPolicy,
}

/// Materializes Claude-private config, MCP, and hook artifacts for one scope.
pub trait ClaudeProvisioner {
    /// # Errors
    ///
    /// Returns a typed failure before the common runtime reserves a terminal.
    fn provision(
        &mut self,
        context: &ProvisionContext,
    ) -> Result<ClaudeProvision, ClaudeProvisionFailure>;
}

/// Render daemon-owned MCP servers as Claude's inline config arguments.
///
/// `serde_json` keeps the command path opaque even if this helper is exercised
/// independently of settings validation.
#[must_use]
pub fn mcp_arguments(usagi_command: &str) -> Vec<String> {
    let mut servers = serde_json::Map::new();
    servers.insert(
        "usagi".to_owned(),
        serde_json::json!({
            "command": usagi_command,
            "args": ["mcp"],
        }),
    );
    vec![
        "--mcp-config".to_owned(),
        serde_json::json!({ "mcpServers": servers }).to_string(),
        "--allowedTools".to_owned(),
        "mcp__usagi".to_owned(),
    ]
}

/// An [`AgentAdapter`] for the code-defined `claude` profile.
#[derive(Debug)]
pub struct ClaudeAdapter<P> {
    provisioner: P,
    profile: AgentProfile,
}

impl<P> ClaudeAdapter<P> {
    #[must_use]
    pub fn new(provisioner: P) -> Self {
        Self::with_revision(provisioner, PROFILE_REVISION)
    }

    /// # Panics
    ///
    /// Panics only if the hard-coded `claude` profile ID stops satisfying the
    /// core canonical-ID contract.
    #[must_use]
    pub fn with_revision(provisioner: P, revision: u32) -> Self {
        Self {
            provisioner,
            profile: AgentProfile::new(
                AgentProfileId::new(DefaultModel::Claude.profile_id())
                    .expect("catalog profile ID is canonical"),
                "Claude",
                revision,
                [
                    AgentCapability::Resume,
                    AgentCapability::InitialPrompt,
                    AgentCapability::Headless,
                    AgentCapability::PhaseReporting,
                    AgentCapability::McpWiring,
                    AgentCapability::SystemPrompt,
                ],
                [LaunchMode::Interactive, LaunchMode::Headless],
            ),
        }
    }

    #[must_use]
    pub fn profile(&self) -> &AgentProfile {
        &self.profile
    }

    /// # Errors
    ///
    /// Returns a typed rejection when a restored snapshot is incompatible with
    /// the adapter's static profile revision.
    pub fn validate_snapshot(
        &self,
        snapshot: &DurableLaunchSnapshot,
    ) -> Result<AgentProfile, LaunchValidationError> {
        validate_snapshot(self, snapshot)
    }
}

impl<P> AgentProfileCatalog for ClaudeAdapter<P> {
    fn find(&self, profile_id: &AgentProfileId) -> Option<AgentProfile> {
        (profile_id == &self.profile.id).then(|| self.profile.clone())
    }
}

impl<P: ClaudeProvisioner> AgentAdapter for ClaudeAdapter<P> {
    fn resolve(&mut self, request: &LaunchRequest) -> Result<ResolvedLaunch, AdapterError> {
        let profile = validate_request(self, request).map_err(AdapterError::Validation)?;
        if request.mode == LaunchMode::Headless && request.initial_prompt.is_none() {
            return Err(AdapterError::Validation(LaunchValidationError::EmptyPrompt));
        }
        let mut provision = self
            .provisioner
            .provision(&ProvisionContext::from_request(request))
            .map_err(|failure| match failure {
                ClaudeProvisionFailure::ExecutableUnavailable => {
                    AdapterError::ExecutableUnavailable
                }
                ClaudeProvisionFailure::MaterializationFailed
                | ClaudeProvisionFailure::InvalidSandboxPolicy => AdapterError::ProvisionFailed,
            })?;
        let provider_resume =
            provider_resume(request, &profile).map_err(AdapterError::Validation)?;
        if let Some(reference) = &provider_resume {
            provision.spawn.append_sensitive_arguments([
                "--resume".to_owned(),
                reference.native_session_id.expose_sensitive().to_owned(),
            ]);
        }
        let plan = render_plan(request, &profile, &provision).map_err(AdapterError::Validation)?;
        let mut durable_request = request.clone();
        durable_request.provider_resume = None;
        Ok(ResolvedLaunch {
            snapshot: DurableLaunchSnapshot::new(durable_request, plan),
            provision: provision.spawn,
            provider_resume,
        })
    }
}

/// `Notification` hook の matcher。利用者の応答を待っている notification type だけを選ぶ。
///
/// Claude Code は matcher を notification type に対する `|` 区切りの完全一致として評価する。
/// 権限確認（`permission_prompt` / `worker_permission_prompt`）、background の agent が入力を
/// 待つ通知（`agent_needs_input`）、MCP elicitation（`elicitation_dialog` /
/// `elicitation_url_dialog`）だけが `waiting` を意味し、それ以外の type は phase を変えない。
/// 応答待ちの type を取りこぼすと、待たされている Agent が turn を終えた Agent と同じに見え、
/// 自動 sleep の対象になる。迷う type は含める側へ倒す。
pub const WAITING_NOTIFICATION_MATCHER: &str = "permission_prompt|worker_permission_prompt|agent_needs_input|elicitation_dialog|elicitation_url_dialog";

/// Claude Code の `--settings` に渡す hook 配線 JSON を組む。
///
/// ライフサイクル event と phase の対応は core の [`AGENT_PHASE_HOOK_EVENTS`] が正本で、
/// この関数はその表をそのまま `usagi agent-phase <phase>` へ写す。報告を受ける側の検証も
/// 同じ表を使うため、配線と検証が分岐しない。すべての起動で `PreToolUse` に
/// `usagi guard-workspace` を並べて scope 外のツール呼び出しを deny する。
/// session では worktree 外への書き込みを、root では repository mutation を拒否する。
/// command hook は `args` を持つ exec form で materialize する。Claude が shell を
/// 介さず `usagi` を直接 spawn するため、path の quote / tokenization に依存せず、daemon も
/// hook process を provider の direct child として認証できる。
///
/// `Notification` だけは [`WAITING_NOTIFICATION_MATCHER`] で絞る。Claude Code は権限確認や
/// elicitation のほかに、応答完了から約 60 秒後の `idle_prompt` や `auth_success` も同じ event で
/// 通知する。matcher なしで配線すると、turn 終了の `Stop`（`ended`）が idle 通知の `waiting` で
/// 上書きされ、放置された Agent が利用者待ちに見え続ける。
#[must_use]
pub fn scoped_settings_json(usagi_command: &str, version: Option<[u32; 3]>) -> String {
    let mut hooks = serde_json::Map::new();
    for (event, phase) in AGENT_PHASE_HOOK_EVENTS {
        if matches!(event, "Interrupt" | "StopFailure") && version < Some([2, 1, 335]) {
            continue;
        }
        let mut entries = vec![serde_json::json!({
            "type": "command",
            "command": usagi_command,
            "args": ["agent-phase", phase.as_token()],
        })];
        if event == "PreToolUse" {
            entries.push(serde_json::json!({
                "type": "command",
                "command": usagi_command,
                "args": ["guard-workspace"],
            }));
        }
        let mut group = serde_json::Map::new();
        if event == "Notification" {
            group.insert("matcher".to_owned(), WAITING_NOTIFICATION_MATCHER.into());
        }
        group.insert("hooks".to_owned(), entries.into());
        hooks.insert(event.to_owned(), serde_json::json!([group]));
    }
    serde_json::json!({ "hooks": hooks }).to_string()
}

fn render_plan(
    request: &LaunchRequest,
    profile: &AgentProfile,
    provision: &ClaudeProvision,
) -> Result<LaunchPlan, LaunchValidationError> {
    let mut argv = Vec::new();
    if request.mode == LaunchMode::Headless {
        argv.push("--print".into());
    }
    // Autonomous delegated session workers run unattended behind usagi's
    // mandatory outer OS sandbox and `guard-workspace` PreToolUse hook.
    // Match Codex (`--ask-for-approval never`) and AGY (`--dangerously-skip-permissions`)
    // only for sandboxed delegated session launches with an initial prompt;
    // root Directors and manual interactive sessions keep Claude's normal
    // permission prompts.
    if request.mode == LaunchMode::Interactive
        && request.scope.session_id.is_some()
        && request.initial_prompt.is_some()
        && provision.spawn.sandbox_launcher().is_some()
    {
        argv.extend(["--permission-mode".into(), "bypassPermissions".into()]);
    }
    if let Some(model) = &request.model {
        argv.extend(["--model".into(), model.as_str().into()]);
    }
    if let Some(prompt) = &request.initial_prompt {
        argv.extend(["--".into(), prompt.clone()]);
    }
    LaunchPlan::new(
        profile.id.clone(),
        profile.revision,
        "claude",
        argv,
        provision.environment_allowlist.clone(),
        provision.working_directory.clone(),
    )
}

fn provider_resume(
    request: &LaunchRequest,
    profile: &AgentProfile,
) -> Result<Option<ProviderResumeRef>, LaunchValidationError> {
    if request.mode != LaunchMode::Interactive {
        return Ok(None);
    }
    if request.resume {
        let reference = request
            .provider_resume
            .as_ref()
            .filter(|reference| {
                reference.provider == ProviderKind::Claude
                    && reference.adapter_revision == profile.revision
                    && reference.scope == request.scope
            })
            .ok_or(LaunchValidationError::ProviderResumeMismatch)?;
        let mut reference = reference.clone();
        reference.last_known_status = ProviderResumeStatus::Active;
        reference.last_known_phase = Some(ProviderResumePhase::Starting);
        Ok(Some(reference))
    } else if request.provider_resume.is_some() {
        Err(LaunchValidationError::ProviderResumeMismatch)
    } else {
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use usagi_core::domain::{
        agent::{LaunchScope, ModelSelector, ProviderCaptureProvenance, ProviderSessionId},
        id::{SessionId, WorkspaceId, WorktreeId},
    };

    struct FakeClaudeProvisioner(Option<Result<ClaudeProvision, ClaudeProvisionFailure>>);

    impl ClaudeProvisioner for FakeClaudeProvisioner {
        fn provision(
            &mut self,
            _: &ProvisionContext,
        ) -> Result<ClaudeProvision, ClaudeProvisionFailure> {
            self.0.take().expect("fake provisioner called once")
        }
    }

    fn request() -> LaunchRequest {
        LaunchRequest {
            profile_id: AgentProfileId::new(DefaultModel::Claude.profile_id()).unwrap(),
            mode: LaunchMode::Headless,
            model: Some(ModelSelector::new("sonnet").unwrap()),
            resume: false,
            provider_resume: None,
            initial_prompt: Some("inspect this workspace".into()),
            scope: LaunchScope {
                workspace_id: WorkspaceId::new(),
                session_id: Some(SessionId::new()),
                worktree_id: WorktreeId::new(),
            },
            required_capabilities: [AgentCapability::McpWiring].into_iter().collect(),
        }
    }

    #[test]
    fn refreshed_prompt_is_limited_to_supported_resumes() {
        for text in ["", "2", "2.1", "2.1.257.0", "2.1.257-dev", "unknown"] {
            assert_eq!(usagi_core::domain::settings::cli_version(text), None);
        }
        for text in ["2.1.257", "2.1.348 (Claude Code)", "3.0.0"] {
            let version = usagi_core::domain::settings::cli_version(text);
            assert_eq!(
                super::snapshot_arguments(true, version),
                ["--system-prompt-snapshot", "off"]
            );
            assert_eq!(
                super::snapshot_arguments(false, version),
                Vec::<String>::new()
            );
        }
        assert_eq!(super::snapshot_arguments(true, None), Vec::<String>::new());
        assert_eq!(
            super::snapshot_arguments(true, Some([2, 1, 256])),
            Vec::<String>::new()
        );
    }

    fn provision() -> ClaudeProvision {
        ClaudeProvision {
            working_directory: PathBuf::from("/workspace"),
            environment_allowlist: [EnvironmentVariableName::new("CLAUDE_CONFIG_DIR").unwrap()]
                .into_iter()
                .collect(),
            spawn: SpawnProvision::new(
                [(
                    EnvironmentVariableName::new("CLAUDE_TOKEN").unwrap(),
                    "secret".into(),
                )],
                vec![
                    "--settings".into(),
                    "/scoped/claude.json".into(),
                    "--append-system-prompt".into(),
                    "ephemeral system prompt".into(),
                ],
            ),
        }
    }

    #[test]
    fn renders_claude_plan_and_keeps_private_provision_outside_snapshot() {
        let mut adapter = ClaudeAdapter::new(FakeClaudeProvisioner(Some(Ok(provision()))));
        let resolved = adapter.resolve(&request()).unwrap();
        assert_eq!(resolved.snapshot.plan.program, "claude");
        assert_eq!(
            resolved.snapshot.plan.argv,
            [
                "--print",
                "--model",
                "sonnet",
                "--",
                "inspect this workspace"
            ]
        );
        let durable = serde_json::to_string(&resolved.snapshot).unwrap();
        assert!(!durable.contains("CLAUDE_TOKEN"));
        assert!(!durable.contains("/scoped/claude.json"));
        assert!(!durable.contains("ephemeral system prompt"));
        assert_eq!(
            resolved.provision.arguments(),
            [
                "--settings",
                "/scoped/claude.json",
                "--append-system-prompt",
                "ephemeral system prompt",
            ]
        );
        assert!(resolved.provider_resume.is_none());
    }

    #[test]
    fn option_like_initial_prompts_are_opaque_positional_values() {
        for prompt in [
            "--version",
            "--settings=/tmp/x",
            "--dangerously-skip-permissions",
            "-c",
        ] {
            let mut request = request();
            request.initial_prompt = Some(prompt.to_owned());
            let mut adapter = ClaudeAdapter::new(FakeClaudeProvisioner(Some(Ok(provision()))));
            let resolved = adapter.resolve(&request).unwrap();

            assert_eq!(
                resolved.snapshot.plan.argv,
                ["--print", "--model", "sonnet", "--", prompt],
                "{prompt} must stay after Claude's option terminator"
            );
        }
    }

    #[test]
    fn argv_matrix_keeps_provision_resume_model_and_prompt_order() {
        fn effective_argv(resolved: &ResolvedLaunch) -> Vec<String> {
            resolved
                .provision
                .arguments()
                .iter()
                .chain(&resolved.snapshot.plan.argv)
                .cloned()
                .collect()
        }

        let mut adapter = ClaudeAdapter::new(FakeClaudeProvisioner(Some(Ok(provision()))));
        let headless = adapter.resolve(&request()).unwrap();
        assert_eq!(
            effective_argv(&headless),
            [
                "--settings",
                "/scoped/claude.json",
                "--append-system-prompt",
                "ephemeral system prompt",
                "--print",
                "--model",
                "sonnet",
                "--",
                "inspect this workspace",
            ]
        );

        let mut interactive_request = request();
        interactive_request.mode = LaunchMode::Interactive;
        let mut adapter = ClaudeAdapter::new(FakeClaudeProvisioner(Some(Ok(provision()))));
        let interactive = adapter.resolve(&interactive_request).unwrap();
        assert!(interactive.provider_resume.is_none());
        assert_eq!(
            effective_argv(&interactive),
            [
                "--settings",
                "/scoped/claude.json",
                "--append-system-prompt",
                "ephemeral system prompt",
                "--model",
                "sonnet",
                "--",
                "inspect this workspace",
            ]
        );

        let mut resume_request = interactive_request.clone();
        resume_request.resume = true;
        let session_id = "captured-claude-session";
        resume_request.provider_resume = Some(ProviderResumeRef {
            provider: ProviderKind::Claude,
            native_session_id: ProviderSessionId::new(session_id).unwrap(),
            adapter_revision: PROFILE_REVISION,
            scope: resume_request.scope.clone(),
            provenance: ProviderCaptureProvenance::ProviderStructured,
            last_known_status: ProviderResumeStatus::Interrupted,
            last_known_phase: Some(ProviderResumePhase::Interrupted),
        });
        let mut adapter = ClaudeAdapter::new(FakeClaudeProvisioner(Some(Ok(provision()))));
        let resumed = adapter.resolve(&resume_request).unwrap();
        assert_eq!(
            effective_argv(&resumed),
            [
                "--settings",
                "/scoped/claude.json",
                "--append-system-prompt",
                "ephemeral system prompt",
                "--resume",
                session_id,
                "--model",
                "sonnet",
                "--",
                "inspect this workspace",
            ]
        );

        let mut no_prompt = request();
        no_prompt.mode = LaunchMode::Interactive;
        no_prompt.initial_prompt = None;
        let mut adapter = ClaudeAdapter::new(FakeClaudeProvisioner(Some(Ok(provision()))));
        let no_prompt = adapter.resolve(&no_prompt).unwrap();
        assert_eq!(no_prompt.snapshot.plan.argv, ["--model", "sonnet"]);
    }

    #[test]
    fn interactive_launch_waits_for_structured_capture_before_resume_is_available() {
        let mut initial = request();
        initial.mode = LaunchMode::Interactive;
        initial.initial_prompt = None;
        let mut adapter = ClaudeAdapter::new(FakeClaudeProvisioner(Some(Ok(provision()))));
        let resolved = adapter.resolve(&initial).unwrap();
        assert!(resolved.provider_resume.is_none());
        assert_eq!(
            resolved.provision.arguments(),
            [
                "--settings",
                "/scoped/claude.json",
                "--append-system-prompt",
                "ephemeral system prompt",
            ]
        );
    }

    #[test]
    fn rejects_missing_headless_prompt_and_provision_failures() {
        let mut missing = request();
        missing.initial_prompt = None;
        let mut adapter = ClaudeAdapter::new(FakeClaudeProvisioner(Some(Err(
            ClaudeProvisionFailure::ExecutableUnavailable,
        ))));
        assert!(matches!(
            adapter.resolve(&missing),
            Err(AdapterError::Validation(LaunchValidationError::EmptyPrompt))
        ));
        assert!(matches!(
            adapter.resolve(&request()),
            Err(AdapterError::ExecutableUnavailable)
        ));
        let mut failed = ClaudeAdapter::new(FakeClaudeProvisioner(Some(Err(
            ClaudeProvisionFailure::MaterializationFailed,
        ))));
        assert!(matches!(
            failed.resolve(&request()),
            Err(AdapterError::ProvisionFailed)
        ));
        let mut invalid_policy = ClaudeAdapter::new(FakeClaudeProvisioner(Some(Err(
            ClaudeProvisionFailure::InvalidSandboxPolicy,
        ))));
        assert!(matches!(
            invalid_policy.resolve(&request()),
            Err(AdapterError::ProvisionFailed)
        ));

        let mut headless_resume = request();
        headless_resume.resume = true;
        let mut adapter = ClaudeAdapter::new(FakeClaudeProvisioner(Some(Ok(provision()))));
        assert!(matches!(
            adapter.resolve(&headless_resume),
            Err(AdapterError::Validation(
                LaunchValidationError::UnsupportedCapability {
                    capability: AgentCapability::HeadlessResume
                }
            ))
        ));
    }

    #[test]
    fn interactive_resume_rejects_missing_or_mismatched_metadata() {
        let mut resume = request();
        resume.mode = LaunchMode::Interactive;
        resume.initial_prompt = None;
        resume.resume = true;
        let mut adapter = ClaudeAdapter::new(FakeClaudeProvisioner(Some(Ok(provision()))));
        assert!(matches!(
            adapter.resolve(&resume),
            Err(AdapterError::Validation(
                LaunchValidationError::ProviderResumeMismatch
            ))
        ));

        resume.resume = false;
        resume.provider_resume = Some(ProviderResumeRef {
            provider: ProviderKind::Claude,
            native_session_id: ProviderSessionId::new("unexpected").unwrap(),
            adapter_revision: 1,
            scope: resume.scope.clone(),
            provenance: ProviderCaptureProvenance::DaemonIssued,
            last_known_status: ProviderResumeStatus::Exited,
            last_known_phase: None,
        });
        let mut adapter = ClaudeAdapter::new(FakeClaudeProvisioner(Some(Ok(provision()))));
        assert!(matches!(
            adapter.resolve(&resume),
            Err(AdapterError::Validation(
                LaunchValidationError::ProviderResumeMismatch
            ))
        ));
    }

    #[test]
    fn session_settings_wire_guard_and_lifecycle_phase_hooks() {
        let old = scoped_settings_json("usagi", None);
        assert!(!old.contains("Interrupt") && !old.contains("StopFailure"));
        let settings: serde_json::Value =
            serde_json::from_str(&scoped_settings_json("/opt/my usagi", Some([2, 1, 335])))
                .unwrap();
        let pre_tool_use = &settings["hooks"]["PreToolUse"][0]["hooks"];
        // 空白を含む path も exec form の command 1 値として保たれる。
        assert_eq!(
            pre_tool_use[0]["command"],
            serde_json::json!("/opt/my usagi")
        );
        assert_eq!(
            pre_tool_use[0]["args"],
            serde_json::json!(["agent-phase", "running"])
        );
        // phase 報告と guard-workspace が PreToolUse に並び、どちらも shell を介さない。
        assert_eq!(
            pre_tool_use[1]["command"],
            serde_json::json!("/opt/my usagi")
        );
        assert_eq!(
            pre_tool_use[1]["args"],
            serde_json::json!(["guard-workspace"])
        );
        assert_eq!(
            settings["hooks"]["SessionStart"][0]["hooks"][0]["command"],
            serde_json::json!("/opt/my usagi")
        );
        assert_eq!(
            settings["hooks"]["SessionStart"][0]["hooks"][0]["args"],
            serde_json::json!(["agent-phase", "ready"])
        );
        // 配線は core の表そのままで、event を落とさない。
        for (event, phase) in AGENT_PHASE_HOOK_EVENTS {
            assert_eq!(
                settings["hooks"][event][0]["hooks"][0]["command"],
                serde_json::json!("/opt/my usagi"),
                "{event}"
            );
            assert_eq!(
                settings["hooks"][event][0]["hooks"][0]["args"],
                serde_json::json!(["agent-phase", phase.as_token()]),
                "{event}"
            );
        }
        assert_eq!(
            settings["hooks"].as_object().unwrap().len(),
            AGENT_PHASE_HOOK_EVENTS.len()
        );
    }

    #[test]
    fn every_scope_keeps_guard_and_phase_hooks() {
        let json = scoped_settings_json("/usr/bin/usagi", Some([2, 1, 335]));
        let settings: serde_json::Value = serde_json::from_str(&json).unwrap();
        let pre_tool_use = &settings["hooks"]["PreToolUse"][0]["hooks"];
        assert_eq!(pre_tool_use.as_array().unwrap().len(), 2);
        assert!(json.contains("guard-workspace"));
        // phase 報告は root でも残る。
        assert_eq!(
            settings["hooks"]["Notification"][0]["hooks"][0]["args"],
            serde_json::json!(["agent-phase", "waiting"])
        );
    }

    #[test]
    fn only_notifications_awaiting_the_user_report_waiting() {
        let json = scoped_settings_json("/usr/bin/usagi", Some([2, 1, 335]));
        let settings: serde_json::Value = serde_json::from_str(&json).unwrap();
        // 応答完了後の `idle_prompt` と `auth_success` は matcher に含めない。含めると turn 終了の
        // `ended` が `waiting` で上書きされ、idle な Agent が自動 sleep の対象から外れ続ける。
        assert_eq!(
            settings["hooks"]["Notification"][0]["matcher"],
            serde_json::json!(
                "permission_prompt|worker_permission_prompt|agent_needs_input|elicitation_dialog|elicitation_url_dialog"
            )
        );
        assert_eq!(
            settings["hooks"]["Notification"].as_array().unwrap().len(),
            1
        );
        let types: Vec<&str> = WAITING_NOTIFICATION_MATCHER.split('|').collect();
        assert!(!types.contains(&"idle_prompt"));
        assert!(!types.contains(&"auth_success"));
        // Claude Code は英数字・`_`・`|` だけの matcher を完全一致の列として評価する。
        assert!(
            WAITING_NOTIFICATION_MATCHER
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '|')
        );
        // matcher を持つのは `Notification` だけで、他の lifecycle event は全発火を報告する。
        for (event, _) in AGENT_PHASE_HOOK_EVENTS {
            assert_eq!(
                settings["hooks"][event][0].get("matcher").is_some(),
                event == "Notification",
                "{event}"
            );
        }
    }

    #[test]
    fn mcp_arguments_wire_only_the_implemented_usagi_server() {
        let arguments = mcp_arguments("/opt/usagi");
        let config: serde_json::Value = serde_json::from_str(&arguments[1]).unwrap();
        assert_eq!(
            config["mcpServers"]
                .as_object()
                .unwrap()
                .keys()
                .collect::<Vec<_>>(),
            ["usagi"]
        );
        assert_eq!(arguments[3], "mcp__usagi");
        assert!(!arguments.join(" ").contains("usagi-llm"));
    }

    #[test]
    fn mcp_arguments_json_escape_untrusted_command() {
        let arguments = mcp_arguments("/opt/\"usagi");
        let config: serde_json::Value = serde_json::from_str(&arguments[1]).unwrap();
        assert_eq!(config["mcpServers"]["usagi"]["command"], "/opt/\"usagi");
        assert!(config["mcpServers"]["owned"].is_null());
    }

    #[test]
    fn exposes_its_profile_and_validates_its_own_durable_snapshot() {
        let mut adapter = ClaudeAdapter::new(FakeClaudeProvisioner(Some(Ok(provision()))));
        assert_eq!(
            adapter.profile().id.as_str(),
            DefaultModel::Claude.profile_id()
        );
        assert_eq!(adapter.profile().revision, PROFILE_REVISION);
        assert!(
            adapter
                .profile()
                .capabilities
                .contains(&AgentCapability::SystemPrompt)
        );
        let snapshot = adapter.resolve(&request()).unwrap().snapshot;
        assert_eq!(
            adapter.validate_snapshot(&snapshot).unwrap(),
            adapter.profile().clone()
        );
    }

    #[test]
    fn delegated_sandboxed_interactive_session_passes_bypass_permissions_only_when_all_guards_hold()
    {
        let sandboxed_provision = || {
            let mut p = provision();
            p.spawn
                .set_sandbox_launcher(crate::usecase::runtime::SandboxLauncher {
                    program: "/opt/usagi/bin/usagi".into(),
                    prefix: vec!["claude-sandbox".into(), "--".into()],
                });
            p
        };

        // 1. Sandboxed interactive delegated session (all 4 guards true) -> passes --permission-mode bypassPermissions.
        let mut delegated = request();
        delegated.mode = LaunchMode::Interactive;
        let mut adapter =
            ClaudeAdapter::new(FakeClaudeProvisioner(Some(Ok(sandboxed_provision()))));
        let resolved = adapter.resolve(&delegated).unwrap();
        assert_eq!(
            resolved.snapshot.plan.argv,
            [
                "--permission-mode",
                "bypassPermissions",
                "--model",
                "sonnet",
                "--",
                "inspect this workspace",
            ]
        );

        // 2. Root interactive launch (session_id: None) -> omits --permission-mode.
        let mut root_launch = delegated.clone();
        root_launch.scope.session_id = None;
        let mut adapter =
            ClaudeAdapter::new(FakeClaudeProvisioner(Some(Ok(sandboxed_provision()))));
        let resolved = adapter.resolve(&root_launch).unwrap();
        assert!(
            !resolved
                .snapshot
                .plan
                .argv
                .iter()
                .any(|arg| arg == "--permission-mode"),
            "root launch must keep normal permission prompts: {:?}",
            resolved.snapshot.plan.argv
        );

        // 3. Manual interactive session (initial_prompt: None) -> omits --permission-mode.
        let mut manual = delegated.clone();
        manual.initial_prompt = None;
        let mut adapter =
            ClaudeAdapter::new(FakeClaudeProvisioner(Some(Ok(sandboxed_provision()))));
        let resolved = adapter.resolve(&manual).unwrap();
        assert!(
            !resolved
                .snapshot
                .plan
                .argv
                .iter()
                .any(|arg| arg == "--permission-mode"),
            "manual interactive session must keep normal permission prompts: {:?}",
            resolved.snapshot.plan.argv
        );

        // 4. Headless launch -> omits --permission-mode (headless uses --print).
        let mut adapter =
            ClaudeAdapter::new(FakeClaudeProvisioner(Some(Ok(sandboxed_provision()))));
        let resolved = adapter.resolve(&request()).unwrap();
        assert!(
            !resolved
                .snapshot
                .plan
                .argv
                .iter()
                .any(|arg| arg == "--permission-mode"),
            "headless launch must not emit interactive permission mode: {:?}",
            resolved.snapshot.plan.argv
        );

        // 5. Unsandboxed interactive delegated session -> omits --permission-mode.
        let mut adapter = ClaudeAdapter::new(FakeClaudeProvisioner(Some(Ok(provision()))));
        let resolved = adapter.resolve(&delegated).unwrap();
        assert!(
            !resolved
                .snapshot
                .plan
                .argv
                .iter()
                .any(|arg| arg == "--permission-mode"),
            "unsandboxed launch must not bypass permissions: {:?}",
            resolved.snapshot.plan.argv
        );
    }
}
