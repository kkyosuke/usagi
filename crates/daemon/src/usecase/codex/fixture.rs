use std::{collections::BTreeSet, path::PathBuf};

use usagi_core::domain::{
    agent::{
        AgentCapability, AgentProfileId, EnvironmentVariableName, LaunchMode, LaunchRequest,
        LaunchScope, LaunchValidationError, ModelSelector, ProviderCaptureProvenance, ProviderKind,
        ProviderResumePhase, ProviderResumeRef, ProviderResumeStatus, ProviderSessionId,
    },
    id::{
        AgentRuntimeId, AgentRuntimeRef, CompletionFence, DaemonGeneration, OperationId, SessionId,
        TerminalId, TerminalRef, WorkspaceId, WorktreeId,
    },
};

use super::{
    CodexAdapter, CodexProvision, CodexProvisionFailure, CodexProvisioner, PROFILE_REVISION,
};
use crate::usecase::resources::StoreError;
use crate::usecase::{
    generation::ProcessIdentity,
    runtime::{
        AdapterError, AgentAdapter, ProvisionContext, PtySpawner, RuntimeCoordinator, RuntimeStore,
        RuntimeStoreSnapshot, SandboxLauncher, SpawnProvision,
    },
    terminal::Geometry,
};

struct FakeCodexProvisioner {
    result: Option<Result<CodexProvision, CodexProvisionFailure>>,
    calls: Vec<ProvisionContext>,
}

impl FakeCodexProvisioner {
    fn ready() -> Self {
        Self {
            result: Some(Ok(CodexProvision {
                cli_version: Some([0, 178, 0]),
                working_directory: PathBuf::from("/worktree"),
                environment_allowlist: [EnvironmentVariableName::new("USAGI_RUNTIME").unwrap()]
                    .into_iter()
                    .collect(),
                spawn: SpawnProvision::new(
                    [(
                        EnvironmentVariableName::new("CODEX_TOKEN").unwrap(),
                        "secret-value".into(),
                    )],
                    vec![
                        "--config".into(),
                        "/scoped/codex.toml".into(),
                        "-c".into(),
                        "developer_instructions=\"ephemeral system prompt\"".into(),
                    ],
                ),
            })),
            calls: Vec::new(),
        }
    }

    fn with_outer_sandbox() -> Self {
        let mut ready = Self::ready();
        ready
            .result
            .as_mut()
            .and_then(|result| result.as_mut().ok())
            .expect("ready provision")
            .spawn
            .set_sandbox_launcher(SandboxLauncher {
                program: "/opt/usagi/bin/usagi".into(),
                prefix: vec!["claude-sandbox".into(), "--".into()],
            });
        ready
    }
}

impl CodexProvisioner for FakeCodexProvisioner {
    fn provision(
        &mut self,
        context: &ProvisionContext,
    ) -> Result<CodexProvision, CodexProvisionFailure> {
        self.calls.push(context.clone());
        self.result.take().expect("fake provisioner called once")
    }
}

fn request(mode: LaunchMode) -> LaunchRequest {
    LaunchRequest {
        profile_id: AgentProfileId::new("codex").unwrap(),
        mode,
        model: Some(ModelSelector::new("gpt-5-codex").unwrap()),
        resume: false,
        provider_resume: None,
        initial_prompt: Some("fix the test".into()),
        scope: LaunchScope {
            workspace_id: WorkspaceId::new(),
            session_id: Some(SessionId::new()),
            worktree_id: WorktreeId::new(),
        },
        required_capabilities: [AgentCapability::McpWiring].into_iter().collect(),
    }
}

#[test]
fn renders_public_interactive_argv_and_materializes_all_codex_artifacts_in_scope() {
    let provisioner = FakeCodexProvisioner::ready();
    let mut adapter = CodexAdapter::new(provisioner);
    let request = request(LaunchMode::Interactive);

    let resolved = adapter.resolve(&request).unwrap();
    let snapshot = resolved.snapshot;

    assert_eq!(snapshot.plan.program, "codex");
    assert_eq!(
        snapshot.plan.argv,
        [
            "--sandbox",
            "workspace-write",
            "--ask-for-approval",
            "never",
            "-m",
            "gpt-5-codex",
            "--",
            "fix the test",
        ]
    );
    assert_eq!(snapshot.plan.working_directory, PathBuf::from("/worktree"));
    assert_eq!(
        adapter.provisioner.calls,
        vec![ProvisionContext::from_request(&request)]
    );
    assert_eq!(
        resolved.provision.arguments(),
        [
            "--config",
            "/scoped/codex.toml",
            "-c",
            "developer_instructions=\"ephemeral system prompt\"",
        ]
    );
    assert_eq!(
        resolved
            .provision
            .environment()
            .get(&EnvironmentVariableName::new("CODEX_TOKEN").unwrap()),
        Some(&"secret-value".into())
    );
}

#[test]
fn root_scope_without_an_outer_launcher_falls_back_to_the_native_read_only_sandbox() {
    for mode in [LaunchMode::Interactive, LaunchMode::Headless] {
        let mut request = request(mode);
        request.scope.session_id = None;
        let snapshot = CodexAdapter::new(FakeCodexProvisioner::ready())
            .resolve(&request)
            .unwrap()
            .snapshot;
        assert!(
            snapshot
                .plan
                .argv
                .windows(2)
                .any(|pair| pair == ["--sandbox", "read-only"])
        );
        let approval_is_never = snapshot
            .plan
            .argv
            .windows(2)
            .any(|pair| pair == ["--ask-for-approval", "never"])
            || snapshot
                .plan
                .argv
                .windows(2)
                .any(|pair| pair == ["-c", "approval_policy=\"never\""]);
        assert!(approval_is_never);
        assert!(!snapshot.plan.argv.iter().any(|argument| {
            argument == "--dangerously-bypass-approvals-and-sandbox"
                || argument == "workspace-write"
        }));
    }
}

#[test]
fn root_scope_with_an_outer_launcher_avoids_a_nested_platform_sandbox() {
    for mode in [LaunchMode::Interactive, LaunchMode::Headless] {
        let mut request = request(mode);
        request.scope.session_id = None;
        let resolved = CodexAdapter::new(FakeCodexProvisioner::with_outer_sandbox())
            .resolve(&request)
            .unwrap();
        assert!(resolved.provision.sandbox_launcher().is_some());
        assert!(
            resolved
                .snapshot
                .plan
                .argv
                .windows(2)
                .any(|pair| pair == ["--sandbox", "danger-full-access"])
        );
        assert!(!resolved.snapshot.plan.argv.iter().any(|argument| {
            argument == "read-only"
                || argument == "workspace-write"
                || argument == "--dangerously-bypass-approvals-and-sandbox"
        }));
    }
}

#[test]
fn interactive_session_with_an_outer_launcher_uses_it_for_git_and_network_boundary() {
    let resolved = CodexAdapter::new(FakeCodexProvisioner::with_outer_sandbox())
        .resolve(&request(LaunchMode::Interactive))
        .unwrap();
    assert!(resolved.provision.sandbox_launcher().is_some());
    assert!(
        resolved
            .snapshot
            .plan
            .argv
            .windows(2)
            .any(|pair| pair == ["--sandbox", "danger-full-access"])
    );
    assert!(!resolved.snapshot.plan.argv.iter().any(|argument| {
        argument == "workspace-write" || argument == "--dangerously-bypass-approvals-and-sandbox"
    }));
}

#[test]
fn renders_resume_only_without_an_initial_prompt() {
    let mut request = request(LaunchMode::Interactive);
    request.resume = true;
    request.initial_prompt = None;
    request.provider_resume = Some(ProviderResumeRef {
        provider: ProviderKind::Codex,
        native_session_id: ProviderSessionId::new("structured-codex-session").unwrap(),
        adapter_revision: PROFILE_REVISION,
        scope: request.scope.clone(),
        provenance: ProviderCaptureProvenance::ProviderStructured,
        last_known_status: ProviderResumeStatus::Interrupted,
        last_known_phase: Some(ProviderResumePhase::Interrupted),
    });
    let mut adapter = CodexAdapter::new(FakeCodexProvisioner::ready());

    let resolved = adapter.resolve(&request).unwrap();

    assert_eq!(
        resolved.snapshot.plan.argv,
        [
            "--sandbox",
            "workspace-write",
            "--ask-for-approval",
            "never",
            "-m",
            "gpt-5-codex",
        ]
    );
    assert_eq!(
        resolved.provision.arguments(),
        [
            "--config",
            "/scoped/codex.toml",
            "-c",
            "developer_instructions=\"ephemeral system prompt\"",
            "resume",
            "structured-codex-session"
        ]
    );
    assert!(
        !resolved
            .snapshot
            .plan
            .argv
            .iter()
            .any(|argument| argument == "structured-codex-session")
    );
    assert!(
        !serde_json::to_string(&resolved.snapshot)
            .unwrap()
            .contains("structured-codex-session")
    );
}

#[test]
fn rejects_resume_without_exact_structured_metadata() {
    let mut resume = request(LaunchMode::Interactive);
    resume.resume = true;
    resume.initial_prompt = None;
    let mut adapter = CodexAdapter::new(FakeCodexProvisioner::ready());
    assert!(matches!(
        adapter.resolve(&resume),
        Err(AdapterError::Validation(
            LaunchValidationError::ProviderResumeMismatch
        ))
    ));

    let mut not_resume = request(LaunchMode::Interactive);
    not_resume.provider_resume = Some(ProviderResumeRef {
        provider: ProviderKind::Codex,
        native_session_id: ProviderSessionId::new("unexpected").unwrap(),
        adapter_revision: 1,
        scope: not_resume.scope.clone(),
        provenance: ProviderCaptureProvenance::ProviderStructured,
        last_known_status: ProviderResumeStatus::Exited,
        last_known_phase: None,
    });
    let mut adapter = CodexAdapter::new(FakeCodexProvisioner::ready());
    assert!(matches!(
        adapter.resolve(&not_resume),
        Err(AdapterError::Validation(
            LaunchValidationError::ProviderResumeMismatch
        ))
    ));
}

#[test]
fn headless_requires_a_prompt_and_exact_resume_metadata() {
    let mut adapter = CodexAdapter::new(FakeCodexProvisioner::ready());
    let mut missing_prompt = request(LaunchMode::Headless);
    missing_prompt.initial_prompt = None;
    assert!(matches!(
        adapter.resolve(&missing_prompt),
        Err(AdapterError::Validation(LaunchValidationError::EmptyPrompt))
    ));

    let mut resume = request(LaunchMode::Headless);
    resume.resume = true;
    assert!(matches!(
        adapter.resolve(&resume),
        Err(AdapterError::Validation(
            LaunchValidationError::ProviderResumeMismatch
        ))
    ));
}

#[test]
fn headless_resume_inherits_model_and_keeps_the_uuid_before_one_literal_prompt() {
    const ID: &str = "019a34d2-874a-73d3-a80e-1bea518dc64e";
    for root in [true, false] {
        let mut req = request(LaunchMode::Headless);
        if root {
            req.scope.session_id = None;
        }
        req.resume = true;
        req.initial_prompt = Some("--new turn".into());
        req.provider_resume = Some(ProviderResumeRef {
            provider: ProviderKind::Codex,
            native_session_id: ProviderSessionId::new(ID).unwrap(),
            adapter_revision: PROFILE_REVISION,
            scope: req.scope.clone(),
            provenance: ProviderCaptureProvenance::ProviderStructured,
            last_known_status: ProviderResumeStatus::Interrupted,
            last_known_phase: None,
        });
        let resolve = |req: &LaunchRequest, version| {
            let mut fake = FakeCodexProvisioner::ready();
            fake.result.as_mut().unwrap().as_mut().unwrap().cli_version = version;
            CodexAdapter::new(fake).resolve(req)
        };
        let current = Some([0, 178, 0]);
        let launch = resolve(&req, current).unwrap();
        let args = launch.provision.arguments();
        assert!(args.ends_with(&[
            "-c".into(),
            super::ROOT_HEADLESS_POLICY.into(),
            "exec".into(),
            "--sandbox".into(),
            if root {
                "read-only".into()
            } else {
                "workspace-write".into()
            },
            "resume".into(),
            ID.into()
        ]));
        assert_eq!(launch.snapshot.plan.argv, ["--", "--new turn"]);
        assert!(
            !serde_json::to_string(&launch.snapshot)
                .unwrap()
                .contains(ID)
        );
        for version in [None, Some([0, 177, 0])] {
            assert!(matches!(
                resolve(&req, version),
                Err(AdapterError::Validation(
                    LaunchValidationError::UnsupportedCapability {
                        capability: AgentCapability::HeadlessResume
                    }
                ))
            ));
        }
        req.initial_prompt = Some("-".into());
        assert!(matches!(
            resolve(&req, current),
            Err(AdapterError::Validation(
                LaunchValidationError::InvalidArgumentVector
            ))
        ));
        req.provider_resume.as_mut().unwrap().native_session_id =
            ProviderSessionId::new("thread-name").unwrap();
        assert!(matches!(
            resolve(&req, current),
            Err(AdapterError::Validation(
                LaunchValidationError::ProviderResumeMismatch
            ))
        ));
    }
}

#[test]
fn renders_headless_exec_and_exposes_the_static_profile() {
    let mut adapter = CodexAdapter::new(FakeCodexProvisioner::ready());
    let snapshot = adapter
        .resolve(&request(LaunchMode::Headless))
        .unwrap()
        .snapshot;

    assert_eq!(adapter.profile().id.as_str(), "codex");
    assert_eq!(
        snapshot.plan.argv,
        [
            "exec",
            "--dangerously-bypass-approvals-and-sandbox",
            "-m",
            "gpt-5-codex",
            "--",
            "fix the test",
        ]
    );
}

#[test]
fn rejects_unknown_profiles_before_provisioning() {
    let mut unknown = request(LaunchMode::Interactive);
    unknown.profile_id = AgentProfileId::new("other").unwrap();
    let mut adapter = CodexAdapter::new(FakeCodexProvisioner::ready());
    assert!(matches!(
        adapter.resolve(&unknown),
        Err(AdapterError::Validation(
            LaunchValidationError::UnknownProfile { profile_id: _ }
        ))
    ));
    assert_eq!(
        adapter.provisioner.calls,
        [] as [crate::usecase::runtime::ProvisionContext; 0]
    );
}

#[test]
fn typed_pre_spawn_provision_failures_do_not_create_a_snapshot() {
    for (failure, expected) in [
        (
            CodexProvisionFailure::ExecutableUnavailable,
            AdapterError::ExecutableUnavailable,
        ),
        (
            CodexProvisionFailure::MaterializationFailed,
            AdapterError::ProvisionFailed,
        ),
    ] {
        let mut provisioner = FakeCodexProvisioner::ready();
        provisioner.result = Some(Err(failure));
        let mut adapter = CodexAdapter::new(provisioner);
        assert_eq!(
            adapter.resolve(&request(LaunchMode::Interactive)).err(),
            Some(expected)
        );
    }
}

#[test]
fn durable_snapshot_contains_no_provisioned_values_and_fails_closed_on_revision_drift() {
    let mut adapter = CodexAdapter::new(FakeCodexProvisioner::ready());
    let resolved = adapter.resolve(&request(LaunchMode::Interactive)).unwrap();
    let serialized = serde_json::to_string(&resolved.snapshot).unwrap();
    assert!(!serialized.contains("secret"));
    assert!(!serialized.contains("credential"));
    assert!(!serialized.contains("scoped/codex.toml"));
    assert!(!serialized.contains("ephemeral system prompt"));
    assert!(adapter.validate_snapshot(&resolved.snapshot).is_ok());

    let newer = CodexAdapter::with_revision(FakeCodexProvisioner::ready(), PROFILE_REVISION + 1);
    assert_eq!(
        newer.validate_snapshot(&resolved.snapshot),
        Err(LaunchValidationError::ProfileRevisionMismatch {
            expected: PROFILE_REVISION,
            actual: PROFILE_REVISION + 1
        })
    );
}

#[test]
fn provisioned_environment_is_an_allowlist_not_an_environment_value_map() {
    let provision = CodexProvision {
        cli_version: Some([0, 178, 0]),
        working_directory: PathBuf::from("/worktree"),
        environment_allowlist: BTreeSet::new(),
        spawn: SpawnProvision::new([], Vec::new()),
    };
    assert!(provision.environment_allowlist.is_empty());
}

#[derive(Default)]
struct Store(Vec<RuntimeStoreSnapshot>);

impl RuntimeStore for Store {
    fn save(&mut self, snapshot: RuntimeStoreSnapshot) -> Result<(), StoreError> {
        self.0.push(snapshot);
        Ok(())
    }
}

struct FakeCodexSpawner {
    calls: usize,
}

impl PtySpawner for FakeCodexSpawner {
    fn spawn(
        &mut self,
        _: &usagi_core::domain::agent::DurableLaunchSnapshot,
        provision: &SpawnProvision,
        _: &TerminalRef,
    ) -> Result<ProcessIdentity, crate::usecase::runtime::SpawnFailure> {
        assert_eq!(
            provision.arguments(),
            [
                "--config",
                "/scoped/codex.toml",
                "-c",
                "developer_instructions=\"ephemeral system prompt\"",
            ]
        );
        assert_eq!(
            provision
                .environment()
                .get(&EnvironmentVariableName::new("CODEX_TOKEN").unwrap()),
            Some(&"secret-value".into())
        );
        self.calls += 1;
        Ok(ProcessIdentity {
            pid: 42,
            start_identity: "fake-start".into(),
            process_group: 42,
        })
    }
}

#[test]
fn runtime_reservation_uses_the_codex_resolver_before_pty_spawn_and_exits_normally() {
    let request = request(LaunchMode::Interactive);
    let generation = DaemonGeneration::new();
    let terminal = TerminalRef {
        daemon_generation: generation,
        terminal_id: TerminalId::new(),
        workspace_id: request.scope.workspace_id,
        session_id: request.scope.session_id,
        worktree_id: request.scope.worktree_id,
    };
    let runtime =
        AgentRuntimeRef::new(AgentRuntimeId::new(), terminal, request.scope.session_id).unwrap();
    let fence = CompletionFence {
        workspace_id: request.scope.workspace_id,
        session_id: request.scope.session_id,
        operation_id: OperationId::new(),
        owner_daemon_generation: generation,
        execution_attempt: 1,
        lifecycle_attempt: 1,
        expected_revision: 1,
    };
    let mut coordinator = RuntimeCoordinator::new(1, 64, 1);
    let mut resolver = CodexAdapter::new(FakeCodexProvisioner::ready());
    let mut store = Store::default();
    let mut spawner = FakeCodexSpawner { calls: 0 };

    coordinator
        .launch(
            &request,
            runtime.clone(),
            fence,
            Geometry { cols: 80, rows: 24 },
            &mut resolver,
            &mut store,
            &mut spawner,
            None,
        )
        .unwrap();

    assert_eq!(spawner.calls, 1);
    assert_eq!(store.0.len(), 2);
    assert_eq!(store.0[0].records[0].launch.plan.program, "codex");
    assert!(
        store.0[0].records[0]
            .launch
            .plan
            .argv
            .contains(&"fix the test".into())
    );
    coordinator.exit(&runtime, 0, &mut store).unwrap();
    assert_eq!(coordinator.occupied_slots(), 0);
}
