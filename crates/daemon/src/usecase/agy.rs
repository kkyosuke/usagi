//! Google Antigravity CLI (`agy`) launch adapter.
//!
//! Antigravity owns its argv grammar and discovers MCP servers and lifecycle
//! hooks from provider-native workspace configuration. The provisioner materializes that
//! ephemeral integration before this adapter renders the public launch plan.

use std::{collections::BTreeSet, path::PathBuf};

use usagi_core::{
    domain::{
        agent::{
            AgentCapability, AgentProfile, AgentProfileId, DurableLaunchSnapshot,
            EnvironmentVariableName, LaunchMode, LaunchPlan, LaunchRequest, LaunchValidationError,
            ProviderKind, ProviderResumePhase, ProviderResumeRef, ProviderResumeStatus,
        },
        settings::DefaultModel,
    },
    usecase::agent::{AgentProfileCatalog, validate_request, validate_snapshot},
};

use super::runtime::{
    AdapterError, AgentAdapter, ProvisionContext, ResolvedLaunch, SpawnProvision,
};

/// Revision 4 uses native workspace configuration and transient system hooks,
/// and supports a new headless turn in an exact conversation. Revision 5 adds
/// the integration through an alias that keeps the launch's working directory
/// first in AGY's sorted workspace list, keeps the `run_command` helper
/// executable, and grants the conversation lock and crash report state.
/// Revision 6 keeps headless prompts literal and ignores child conversation phases.
/// Revision 7 reports tool completion as ongoing work.
/// Revision 8 supports role-specific reasoning effort.
pub const PROFILE_REVISION: u32 = 8;

/// Private launch context consumed by the provider-native system prompt hook.
/// Values exist only in the spawned process environment, never in snapshots.
pub const SYSTEM_PROMPT_ENV: &str = "USAGI_AGY_SYSTEM_PROMPT";

/// Product-private provisioning result for one Antigravity launch.
pub struct AgyProvision {
    pub working_directory: PathBuf,
    pub environment_allowlist: BTreeSet<EnvironmentVariableName>,
    pub spawn: SpawnProvision,
    /// Scope and role instructions injected as transient system context.
    pub system_prompt: String,
}

/// Typed failures raised before Antigravity is reserved or spawned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AgyProvisionFailure {
    ExecutableUnavailable,
    MaterializationFailed,
}

/// Materializes Antigravity's MCP/hook workspace configuration and sandbox inputs for one scope.
pub trait AgyProvisioner {
    /// # Errors
    ///
    /// Returns a typed failure when the executable, configuration, prompt, or sandbox
    /// inputs cannot be prepared.
    fn provision(
        &mut self,
        context: &ProvisionContext,
    ) -> Result<AgyProvision, AgyProvisionFailure>;
}

/// Antigravity's code-defined daemon profile.
#[derive(Debug)]
pub struct AgyAdapter<P> {
    provisioner: P,
    profile: AgentProfile,
}

impl<P> AgyAdapter<P> {
    #[must_use]
    pub fn new(provisioner: P) -> Self {
        Self::with_revision(provisioner, PROFILE_REVISION)
    }

    /// # Panics
    ///
    /// Panics only if the hard-coded `agy` profile ID stops satisfying the
    /// core canonical-ID contract.
    #[must_use]
    pub fn with_revision(provisioner: P, revision: u32) -> Self {
        Self {
            provisioner,
            profile: AgentProfile::new(
                AgentProfileId::new(DefaultModel::Agy.profile_id())
                    .expect("catalog profile ID is canonical"),
                "Antigravity",
                revision,
                [
                    AgentCapability::Resume,
                    AgentCapability::InitialPrompt,
                    AgentCapability::Headless,
                    AgentCapability::HeadlessResume,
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
    /// this Antigravity integration revision.
    pub fn validate_snapshot(
        &self,
        snapshot: &DurableLaunchSnapshot,
    ) -> Result<AgentProfile, LaunchValidationError> {
        validate_snapshot(self, snapshot)
    }
}

impl<P> AgentProfileCatalog for AgyAdapter<P> {
    fn find(&self, profile_id: &AgentProfileId) -> Option<AgentProfile> {
        (profile_id == &self.profile.id).then(|| self.profile.clone())
    }
}

impl<P: AgyProvisioner> AgentAdapter for AgyAdapter<P> {
    fn resolve(&mut self, request: &LaunchRequest) -> Result<ResolvedLaunch, AdapterError> {
        let profile = validate_request(self, request).map_err(AdapterError::Validation)?;
        if request.mode == LaunchMode::Headless && request.initial_prompt.is_none() {
            return Err(AdapterError::Validation(LaunchValidationError::EmptyPrompt));
        }
        let provider_resume =
            validate_provider_resume(request, &profile).map_err(AdapterError::Validation)?;
        let mut provision = self
            .provisioner
            .provision(&ProvisionContext::from_request(request))
            .map_err(|failure| match failure {
                AgyProvisionFailure::ExecutableUnavailable => AdapterError::ExecutableUnavailable,
                AgyProvisionFailure::MaterializationFailed => AdapterError::ProvisionFailed,
            })?;
        provision.spawn.insert_daemon_environment(
            EnvironmentVariableName::new(SYSTEM_PROMPT_ENV)
                .expect("literal environment variable name is valid"),
            std::mem::take(&mut provision.system_prompt),
        );
        if let Some(reference) = &provider_resume {
            provision.spawn.append_sensitive_arguments([
                "--conversation".to_owned(),
                reference.native_session_id.expose_sensitive().to_owned(),
            ]);
        }
        if let Some(prompt) = &request.initial_prompt {
            provision.spawn.append_sensitive_arguments([
                match request.mode {
                    LaunchMode::Interactive => "--prompt-interactive".to_owned(),
                    LaunchMode::Headless => "--print".to_owned(),
                },
                prompt.clone(),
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

fn render_plan(
    request: &LaunchRequest,
    profile: &AgentProfile,
    provision: &AgyProvision,
) -> Result<LaunchPlan, LaunchValidationError> {
    let mut argv = vec![
        "--dangerously-skip-permissions".to_owned(),
        "--mode".to_owned(),
        "accept-edits".to_owned(),
        // Default AGY logs use dynamically named files below global state.
        // Routing this managed launch to a device keeps that directory outside
        // the sandbox write allowlist without losing terminal diagnostics.
        "--log-file".to_owned(),
        "/dev/null".to_owned(),
    ];
    // Automated prompts are opaque text, even when a line begins with a skill name.
    if request.mode == LaunchMode::Headless {
        argv.push("--disable-slash-commands".into());
    }
    if let Some(model) = &request.model {
        argv.extend(["--model".to_owned(), model.as_str().to_owned()]);
    }
    LaunchPlan::new(
        profile.id.clone(),
        profile.revision,
        DefaultModel::Agy.command(),
        argv,
        provision.environment_allowlist.clone(),
        provision.working_directory.clone(),
    )
}

fn validate_provider_resume(
    request: &LaunchRequest,
    profile: &AgentProfile,
) -> Result<Option<ProviderResumeRef>, LaunchValidationError> {
    if !request.resume {
        return request
            .provider_resume
            .is_none()
            .then_some(None)
            .ok_or(LaunchValidationError::ProviderResumeMismatch);
    }
    let reference = request
        .provider_resume
        .as_ref()
        .filter(|reference| {
            reference.provider == ProviderKind::Agy
                && reference.adapter_revision == profile.revision
                && reference.scope == request.scope
        })
        .ok_or(LaunchValidationError::ProviderResumeMismatch)?;
    let mut reference = reference.clone();
    reference.last_known_status = ProviderResumeStatus::Active;
    reference.last_known_phase = Some(ProviderResumePhase::Starting);
    Ok(Some(reference))
}

#[cfg(test)]
mod tests {
    use super::*;
    use usagi_core::domain::{
        agent::{LaunchScope, ModelSelector, ProviderCaptureProvenance, ProviderSessionId},
        id::{SessionId, WorkspaceId, WorktreeId},
    };

    struct FakeAgyProvisioner(Option<Result<AgyProvision, AgyProvisionFailure>>);

    impl AgyProvisioner for FakeAgyProvisioner {
        fn provision(&mut self, _: &ProvisionContext) -> Result<AgyProvision, AgyProvisionFailure> {
            self.0.take().expect("fake provisioner called once")
        }
    }

    fn request(mode: LaunchMode) -> LaunchRequest {
        LaunchRequest {
            profile_id: AgentProfileId::new("agy").unwrap(),
            mode,
            model: Some(ModelSelector::new("gemini-3.8-flash-high").unwrap()),
            resume: false,
            provider_resume: None,
            initial_prompt: Some("inspect this workspace".to_owned()),
            scope: LaunchScope {
                workspace_id: WorkspaceId::new(),
                session_id: Some(SessionId::new()),
                worktree_id: WorktreeId::new(),
            },
            required_capabilities: [AgentCapability::McpWiring, AgentCapability::SystemPrompt]
                .into_iter()
                .collect(),
        }
    }

    fn provision() -> AgyProvision {
        AgyProvision {
            working_directory: PathBuf::from("/workspace"),
            environment_allowlist: [EnvironmentVariableName::new("GEMINI_API_KEY").unwrap()]
                .into_iter()
                .collect(),
            spawn: SpawnProvision::new(
                [(
                    EnvironmentVariableName::new("GEMINI_API_KEY").unwrap(),
                    "secret".into(),
                )],
                vec!["--plugin-materialized".into()],
            ),
            system_prompt: "obey the scoped contract".into(),
        }
    }

    fn adapter() -> AgyAdapter<FakeAgyProvisioner> {
        AgyAdapter::new(FakeAgyProvisioner(Some(Ok(provision()))))
    }

    #[test]
    fn renders_interactive_and_headless_argv_with_scoped_prompt() {
        let interactive = adapter()
            .resolve(&request(LaunchMode::Interactive))
            .unwrap();
        assert_eq!(interactive.snapshot.plan.program, "agy");
        assert_eq!(
            interactive.snapshot.plan.argv,
            [
                "--dangerously-skip-permissions",
                "--mode",
                "accept-edits",
                "--log-file",
                "/dev/null",
                "--model",
                "gemini-3.8-flash-high",
            ]
        );
        assert_eq!(
            interactive.provision.arguments(),
            [
                "--plugin-materialized",
                "--prompt-interactive",
                "inspect this workspace",
            ]
        );
        let durable = serde_json::to_string(&interactive.snapshot).unwrap();
        assert!(!durable.contains("secret"));
        assert!(!durable.contains("obey the scoped contract"));
        assert!(interactive.provider_resume.is_none());
        assert_eq!(
            interactive
                .provision
                .compose_environment(&std::collections::BTreeMap::default())[SYSTEM_PROMPT_ENV],
            "obey the scoped contract"
        );

        let mut task = request(LaunchMode::Headless);
        task.initial_prompt = Some("/review as literal text".into());
        let headless = adapter().resolve(&task).unwrap();
        assert_eq!(
            &headless.provision.arguments()[1..],
            ["--print", "/review as literal text"]
        );
        assert!(
            headless
                .snapshot
                .plan
                .argv
                .iter()
                .any(|arg| arg == "--disable-slash-commands")
        );
    }

    #[test]
    fn interactive_launch_without_task_keeps_system_context_without_submitting_a_turn() {
        let mut request = request(LaunchMode::Interactive);
        request.initial_prompt = None;
        let resolved = adapter().resolve(&request).unwrap();
        assert_eq!(resolved.provision.arguments(), ["--plugin-materialized"]);
        let public = std::collections::BTreeMap::from([(
            SYSTEM_PROMPT_ENV.to_owned(),
            "untrusted override".to_owned(),
        )]);
        assert_eq!(
            resolved.provision.compose_environment(&public)[SYSTEM_PROMPT_ENV],
            "obey the scoped contract"
        );
    }

    #[test]
    fn exact_resume_uses_private_conversation_argument_without_new_turn() {
        let mut request = request(LaunchMode::Interactive);
        request.resume = true;
        request.initial_prompt = None;
        request.provider_resume = Some(ProviderResumeRef {
            provider: ProviderKind::Agy,
            native_session_id: ProviderSessionId::new("agy-conversation").unwrap(),
            adapter_revision: PROFILE_REVISION,
            scope: request.scope.clone(),
            provenance: ProviderCaptureProvenance::ProviderStructured,
            last_known_status: ProviderResumeStatus::Interrupted,
            last_known_phase: Some(ProviderResumePhase::Interrupted),
        });
        let resolved = adapter().resolve(&request).unwrap();
        assert_eq!(
            resolved.provision.arguments(),
            [
                "--plugin-materialized",
                "--conversation",
                "agy-conversation"
            ]
        );
        assert_eq!(
            resolved.snapshot.plan.argv,
            [
                "--dangerously-skip-permissions",
                "--mode",
                "accept-edits",
                "--log-file",
                "/dev/null",
                "--model",
                "gemini-3.8-flash-high",
            ]
        );
        assert!(
            !serde_json::to_string(&resolved.snapshot)
                .unwrap()
                .contains("agy-conversation")
        );
        request.initial_prompt = Some("continue".to_owned());
        let continued = adapter().resolve(&request).unwrap();
        assert_eq!(
            continued.provision.arguments(),
            [
                "--plugin-materialized",
                "--conversation",
                "agy-conversation",
                "--prompt-interactive",
                "continue"
            ]
        );
        request.mode = LaunchMode::Headless;
        request.initial_prompt = Some("--version\n続きだけ答えて".to_owned());
        let headless = adapter().resolve(&request).unwrap();
        assert_eq!(
            headless.provision.arguments(),
            [
                "--plugin-materialized",
                "--conversation",
                "agy-conversation",
                "--print",
                "--version\n続きだけ答えて"
            ]
        );
        assert_eq!(
            headless
                .provision
                .compose_environment(&std::collections::BTreeMap::default())[SYSTEM_PROMPT_ENV],
            "obey the scoped contract"
        );
        assert!(
            !serde_json::to_string(&headless.snapshot)
                .unwrap()
                .contains("agy-conversation")
        );
    }

    #[test]
    fn invalid_resume_and_headless_requests_fail_closed() {
        let mut missing = request(LaunchMode::Interactive);
        missing.resume = true;
        assert!(matches!(
            adapter().resolve(&missing),
            Err(AdapterError::Validation(
                LaunchValidationError::ProviderResumeMismatch
            ))
        ));

        let mut headless = request(LaunchMode::Headless);
        headless.initial_prompt = None;
        assert!(matches!(
            adapter().resolve(&headless),
            Err(AdapterError::Validation(LaunchValidationError::EmptyPrompt))
        ));

        let mut unsupported = request(LaunchMode::Headless);
        unsupported.resume = true;
        assert!(matches!(
            adapter().resolve(&unsupported),
            Err(AdapterError::Validation(
                LaunchValidationError::ProviderResumeMismatch
            ))
        ));
    }

    #[test]
    fn provision_failures_and_snapshot_revision_are_typed() {
        for (failure, expected) in [
            (
                AgyProvisionFailure::ExecutableUnavailable,
                AdapterError::ExecutableUnavailable,
            ),
            (
                AgyProvisionFailure::MaterializationFailed,
                AdapterError::ProvisionFailed,
            ),
        ] {
            let mut adapter = AgyAdapter::new(FakeAgyProvisioner(Some(Err(failure))));
            assert!(matches!(
                adapter.resolve(&request(LaunchMode::Interactive)),
                Err(error) if error == expected
            ));
        }
        let resolved = adapter()
            .resolve(&request(LaunchMode::Interactive))
            .unwrap();
        assert!(
            AgyAdapter::new(FakeAgyProvisioner(None))
                .validate_snapshot(&resolved.snapshot)
                .is_ok()
        );
        assert!(
            AgyAdapter::with_revision(FakeAgyProvisioner(None), PROFILE_REVISION + 1)
                .validate_snapshot(&resolved.snapshot)
                .is_err()
        );
    }
}
