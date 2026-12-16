//! Agent の受け入れ判定（admission）と容量確保、commit。

use anyhow::Result;

use super::{
    AgentAdmission, AgentAdmissionReservation, AgentCapability, AgentId, AgentLaunchContext,
    AgentLaunchIntent, AgentPhase, AgentResumeRelation, AgentResumeTarget, AgentRuntime,
    AgentRuntimeId, AgentRuntimeRef, AgentStatus, BTreeSet, CallerRef, CompletionFence,
    DispatchBinding, DispatchCredentialProvenance, DispatchRun, ErrorCode, LaunchMode,
    LaunchRequest, LaunchScope, McpCaller, ModelSelector, OperationId, ProtocolError,
    ProviderResumeReason, RunStatus, RuntimeAuthorization, SessionScopeResolver, TerminalId,
    TerminalRef, UserDecisionOwner, Utc, WorkerRef, agent_operation_digest,
    dispatch_admission_incomplete, dispatch_agent_not_found, dispatch_binding_unavailable,
    durable_operation_outcome, is_resume_source_state, map_dispatch_storage_error,
    map_orchestration_error, map_runtime_error, map_scope_error,
};
use usagi_core::domain::agent::{AgentLaunchOrigin, AgentLaunchProvenance, AgentLaunchSource};

impl AgentRuntime {
    /// Keep an Agent's creator through fresh conversations as well as exact
    /// resume. A retained legacy run or an expired audit never acquires a
    /// guessed creation source from its next launch.
    fn provenance_for_agent(
        &self,
        agent: AgentId,
        launched: AgentLaunchOrigin,
        fresh_identity: bool,
    ) -> Result<AgentLaunchProvenance, ProtocolError> {
        let previous = self
            .dispatch
            .runs()
            .map_err(map_dispatch_storage_error)?
            .into_iter()
            .filter(|run| run.agent_id == agent)
            .max_by_key(|run| (run.started_at, run.run_id));
        let created = match previous {
            None if fresh_identity => Some(launched.clone()),
            None => None,
            Some(run) => self
                .coordinator
                .records()
                .find(|record| record.operation.operation_id == run.run_id)
                .and_then(|record| record.launch_provenance.as_ref())
                .and_then(|provenance| provenance.created.clone()),
        };
        Ok(AgentLaunchProvenance {
            agent_id: Some(agent),
            created,
            launched,
        })
    }

    /// Frees one slot at saturation by sleeping the oldest completed turn that
    /// can be resumed exactly. Running, waiting, merely ready Agents,
    /// `keep_alive` sessions, and parents awaiting active delegated children
    /// are never selected automatically. Session workers are preferred over
    /// root Directors. Fails closed (`Ok(false)`) when `excluded` is `None`.
    pub(super) fn sleep_one_for_capacity(
        &mut self,
        scope: &dyn SessionScopeResolver,
    ) -> Result<bool, ProtocolError> {
        if !self.coordinator.concurrency().is_saturated() {
            return Ok(false);
        }
        let Some(excluded) = scope.kept_alive_sessions() else {
            return Ok(false);
        };
        let active_parents = self
            .dispatch
            .active_delegation_parents()
            .map_err(map_dispatch_storage_error)?;
        let records = self.coordinator.records().collect::<Vec<_>>();
        let mut candidate: Option<&crate::usecase::runtime::DurableRuntimeRecord> = None;
        for record in &records {
            let kept_alive = record
                .runtime
                .session_id
                .is_some_and(|session_id| excluded.contains(&session_id));
            let waiting_on_children = self
                .agent_id_for_record(record)
                .is_some_and(|agent_id| active_parents.contains(&agent_id));
            let eligible = !kept_alive
                && !waiting_on_children
                && record.state == crate::usecase::runtime::RuntimeState::Running
                && self
                    .reported_phases
                    .get(&record.runtime.agent_runtime_id)
                    .is_some_and(|phase| *phase == AgentPhase::Ended)
                && self.resume_source_availability(record, &records).0;
            if !eligible {
                continue;
            }
            let key = (
                record.runtime.session_id.is_none(),
                record.operation.operation_id,
            );
            match candidate {
                None => candidate = Some(record),
                Some(old)
                    if key < (old.runtime.session_id.is_none(), old.operation.operation_id) =>
                {
                    candidate = Some(record);
                }
                Some(_) => {}
            }
        }
        let Some(candidate) = candidate else {
            return Ok(false);
        };
        let runtime_ids = [candidate.runtime.agent_runtime_id.as_str()]
            .into_iter()
            .collect::<BTreeSet<_>>();
        self.sleep_runtime_ids(&runtime_ids).map(|count| count == 1)
    }

    #[allow(clippy::too_many_lines)] // Admission keeps its durable prepare/spawn/commit order visible.
    pub(super) fn admit_dispatch(
        &mut self,
        operation: OperationId,
        launch: &AgentLaunchIntent,
        prompt: &str,
        worker: &usagi_core::domain::agent::Agent,
        caller: &CallerRef,
        semantic_key: &str,
        scope: &dyn SessionScopeResolver,
        mut context: AgentLaunchContext,
    ) -> Result<AgentAdmission, ProtocolError> {
        if let Some(existing) = self
            .dispatch
            .admission(operation)
            .map_err(map_dispatch_storage_error)?
        {
            return Err(if existing.semantic_key == semantic_key {
                dispatch_admission_incomplete()
            } else {
                ProtocolError::new(
                    ErrorCode::IdempotencyConflict,
                    "operation id was reused with a different dispatch",
                )
            });
        }
        if self
            .dispatch
            .run(operation)
            .map_err(map_dispatch_storage_error)?
            .is_some()
        {
            return Err(ProtocolError::new(
                ErrorCode::OwnershipUnknown,
                "legacy agent admission is incomplete and cannot be spawned again",
            ));
        }
        let resolved = scope
            .resolve_available_scope(launch.workspace, launch.session)
            .map_err(map_scope_error)?;
        let terminal = TerminalRef {
            daemon_generation: self.active_generation()?,
            terminal_id: TerminalId::new(),
            workspace_id: launch.workspace,
            session_id: launch.session,
            worktree_id: resolved.worktree_id,
        };
        let runtime = AgentRuntimeRef::new(AgentRuntimeId::new(), terminal.clone(), launch.session)
            .expect("terminal and runtime session are constructed from the same launch");
        let fence = CompletionFence {
            workspace_id: launch.workspace,
            session_id: launch.session,
            operation_id: operation,
            owner_daemon_generation: self.active_generation()?,
            execution_attempt: 1,
            lifecycle_attempt: 1,
            expected_revision: 0,
        };
        let request = LaunchRequest {
            profile_id: worker.runtime.clone(),
            mode: LaunchMode::Interactive,
            // `default` is usagi's provider-default selector, not a model
            // slug understood by every CLI (notably AGY and Codex).
            model: (worker.model.as_str() != "default").then(|| worker.model.clone()),
            resume: false,
            provider_resume: None,
            initial_prompt: Some(prompt.to_owned()),
            scope: LaunchScope {
                workspace_id: launch.workspace,
                session_id: launch.session,
                worktree_id: resolved.worktree_id,
            },
            required_capabilities: [AgentCapability::McpWiring, AgentCapability::SystemPrompt]
                .into_iter()
                .collect(),
        };
        let fresh_identity = self
            .dispatch
            .agent(worker.agent_id)
            .map_err(map_dispatch_storage_error)?
            .is_none();
        if context.source == AgentLaunchSource::Mcp {
            context.caller = Some(caller.clone());
        } else {
            context.caller = None;
            context.caller_operation_id = None;
        }
        let provenance =
            self.provenance_for_agent(worker.agent_id, context.origin(operation), fresh_identity)?;
        let authorization = RuntimeAuthorization {
            runtime,
            operation: fence,
            mcp_allowed: true,
            launch_provenance: Some(provenance),
            user_decision_owner: Some(UserDecisionOwner {
                workspace_id: launch.workspace,
                session_id: worker.session_id,
                caller: caller.clone(),
                run_id: operation,
            }),
            user_decision_owner_aliases: Vec::new(),
        };
        let credential = OperationId::new().to_string();
        let mut reserved_worker = worker.clone();
        reserved_worker.status = AgentStatus::Starting;
        reserved_worker.current_run = Some(operation);
        self.sleep_one_for_capacity(scope)?;
        self.dispatch
            .reserve_admission_for_workspace(
                launch.workspace,
                reserved_worker,
                DispatchRun {
                    run_id: operation,
                    agent_id: worker.agent_id,
                    prompt: prompt.to_owned(),
                    started_at: Utc::now(),
                    ended_at: None,
                    status: RunStatus::Preparing,
                },
                DispatchBinding {
                    run_id: operation,
                    caller: caller.clone(),
                    worker: WorkerRef {
                        session_id: worker.session_id,
                        agent_id: worker.agent_id,
                    },
                },
                AgentAdmissionReservation {
                    operation_id: operation,
                    semantic_key: semantic_key.to_owned(),
                    credential_provenance: DispatchCredentialProvenance::DaemonMintedEphemeral,
                },
            )
            .map_err(map_dispatch_storage_error)?;
        self.mcp_callers.insert(
            credential.clone(),
            McpCaller {
                runtime: authorization.runtime.clone(),
                operation,
                child: None,
            },
        );
        if let Err(error) = crate::usecase::orchestration::launch_with_semantic(
            &mut self.coordinator,
            &mut self.registry,
            &authorization,
            &request,
            self.geometry,
            &mut *self.store,
            &mut *self.pty,
            Some(credential.clone()),
            semantic_key.to_owned(),
        ) {
            self.rollback_uncommitted_admission(operation, &credential, &authorization.runtime);
            return Err(map_orchestration_error(error));
        }
        self.commit_admission(operation, &credential, &authorization.runtime)?;
        Ok(AgentAdmission {
            operation_id: operation.to_string(),
            revision: 1,
            runtime: authorization.runtime.clone(),
            terminal,
            continuation: self
                .coordinator
                .record_for(&authorization.runtime)
                .ok()
                .and_then(|record| record.continuation),
            resume_relation: None,
            completed: false,
            semantic_digest: Some(agent_operation_digest(semantic_key)),
        })
    }

    #[allow(clippy::too_many_lines)] // Admission atomically fences launch, caller registration, and replay state.
    #[allow(clippy::too_many_arguments)] // Repair, audit origin, and an optional new provider turn must remain distinct from the exact source fence.
    pub(super) fn admit_resume_exact(
        &mut self,
        operation: OperationId,
        target: &AgentResumeTarget,
        semantic_key: &str,
        scope: &dyn SessionScopeResolver,
        repair_revision: Option<u32>,
        launch_origin: Option<AgentLaunchOrigin>,
        prompt: Option<super::ResumePrompt<'_>>,
    ) -> Result<AgentAdmission, ProtocolError> {
        if self
            .dispatch
            .admission(operation)
            .map_err(map_dispatch_storage_error)?
            .is_some()
            || self
                .dispatch
                .run(operation)
                .map_err(map_dispatch_storage_error)?
                .is_some()
        {
            return Err(ProtocolError::new(
                ErrorCode::OwnershipUnknown,
                "agent resume admission is incomplete and cannot be spawned again",
            ));
        }
        let records = self.coordinator.records().collect::<Vec<_>>();
        let source = records
            .iter()
            .find(|record| record.runtime.agent_runtime_id == target.runtime_id)
            .ok_or_else(|| {
                ProtocolError::new(ErrorCode::StaleTarget, "agent resume target is stale")
            })?;
        if source.continuation != Some(target.continuation)
            || source.resume_source != Some(target.source)
            || source.runtime.terminal.workspace_id != target.workspace_id
            || source.runtime.session_id != target.session_id
            || source.runtime.terminal.session_id != target.session_id
            || source.runtime.terminal.worktree_id != target.worktree_id
            || source.launch.request.scope.workspace_id != target.workspace_id
            || source.launch.request.scope.session_id != target.session_id
            || source.launch.request.scope.worktree_id != target.worktree_id
            || source.launch.plan.profile_revision != target.adapter_revision
        {
            return Err(ProtocolError::new(
                ErrorCode::StaleTarget,
                "agent resume target fences do not match durable state",
            ));
        }
        if !is_resume_source_state(source.state) {
            return Err(ProtocolError::new(
                ErrorCode::InvalidArgument,
                "agent resume source is still live or is not interrupted",
            ));
        }
        if let Some(replacement_id) = source.superseded_by {
            let Some(replacement) = records
                .iter()
                .find(|record| record.runtime.agent_runtime_id == replacement_id)
            else {
                return Err(ProtocolError::new(
                    ErrorCode::StaleTarget,
                    "agent resume replacement history was collected",
                ));
            };
            if (prompt.is_some() || replacement.launch.request.initial_prompt.is_some())
                && replacement.semantic_key.as_deref() != Some(semantic_key)
            {
                return Err(ProtocolError::new(
                    ErrorCode::IdempotencyConflict,
                    "agent resume source was consumed by a different turn; select its current target",
                ));
            }
            debug_assert_eq!(replacement.resumed_from, Some(target.source));
            debug_assert_eq!(replacement.continuation, Some(target.continuation));
            return durable_operation_outcome(replacement);
        }
        let (available, reason) = match repair_revision {
            Some(revision) => {
                self.resume_source_availability_at_revision(source, &records, revision)
            }
            None => self.resume_source_availability(source, &records),
        };
        if !available {
            let (code, message) = match reason {
                ProviderResumeReason::LiveOrOwnershipUnknown => (
                    ErrorCode::OwnershipUnknown,
                    "agent resume replacement is live or ownership is unknown",
                ),
                _ => (ErrorCode::Unavailable, "agent resume source is unavailable"),
            };
            return Err(ProtocolError::new(code, message));
        }
        let resolved = scope
            .resolve_available_scope(target.workspace_id, target.session_id)
            .map_err(map_scope_error)?;
        if resolved.worktree_id != target.worktree_id {
            return Err(ProtocolError::new(
                ErrorCode::StaleTarget,
                "agent resume worktree incarnation is stale",
            ));
        }
        let mut reference = source
            .provider_resume
            .as_ref()
            .expect("available exact source has provider resume metadata")
            .clone();
        reference.adapter_revision =
            repair_revision.unwrap_or_else(|| self.compatible_resume_revision(source));
        let profile_id = source.launch.plan.profile_id.clone();
        let terminal = TerminalRef {
            daemon_generation: self.active_generation()?,
            terminal_id: TerminalId::new(),
            workspace_id: target.workspace_id,
            session_id: target.session_id,
            worktree_id: resolved.worktree_id,
        };
        let runtime =
            AgentRuntimeRef::new(AgentRuntimeId::new(), terminal.clone(), target.session_id)
                .expect("terminal and runtime session are constructed from the same resume");
        let fence = CompletionFence {
            workspace_id: target.workspace_id,
            session_id: target.session_id,
            operation_id: operation,
            owner_daemon_generation: self.active_generation()?,
            execution_attempt: 1,
            lifecycle_attempt: 1,
            expected_revision: 0,
        };
        let (mode, initial_prompt) = match prompt {
            Some(super::ResumePrompt::Interactive(text)) => (LaunchMode::Interactive, Some(text)),
            Some(super::ResumePrompt::Headless(text)) => (LaunchMode::Headless, Some(text)),
            None => (LaunchMode::Interactive, None),
        };
        let request = LaunchRequest {
            profile_id: profile_id.clone(),
            mode,
            model: source.launch.request.model.clone(),
            resume: true,
            provider_resume: Some(reference),
            initial_prompt: initial_prompt.map(str::to_owned),
            scope: LaunchScope {
                workspace_id: target.workspace_id,
                session_id: target.session_id,
                worktree_id: resolved.worktree_id,
            },
            required_capabilities: [AgentCapability::McpWiring, AgentCapability::SystemPrompt]
                .into_iter()
                .collect(),
        };
        let superseded = [source.runtime.clone()];
        let source_binding = self
            .source_binding_for_resume(source)?
            .ok_or_else(dispatch_binding_unavailable)?;
        let decision_authority = self.user_decision_authority_for_record(source, &records)?;
        let authorization = RuntimeAuthorization {
            runtime,
            operation: fence,
            mcp_allowed: true,
            launch_provenance: launch_origin.map(|launched| AgentLaunchProvenance {
                agent_id: Some(source_binding.worker.agent_id),
                created: source
                    .launch_provenance
                    .as_ref()
                    .and_then(|provenance| provenance.created.clone()),
                launched,
            }),
            user_decision_owner: Some(decision_authority.owner.clone()),
            user_decision_owner_aliases: decision_authority.aliases,
        };
        let credential = OperationId::new().to_string();
        // A tuple no longer identifies an Agent: same-session peers may use
        // the same provider/model. Preserve the exact source's mailbox identity.
        let mut worker = self
            .dispatch
            .agent_in_workspace(target.workspace_id, source_binding.worker.agent_id)
            .map_err(map_dispatch_storage_error)?
            .filter(|worker| worker.session_id == target.session_id && worker.runtime == profile_id)
            .ok_or_else(dispatch_agent_not_found)?;
        self.require_peer_stopped_except(worker.agent_id, Some(source.operation.operation_id))?;
        worker.status = AgentStatus::Starting;
        worker.current_run = Some(operation);
        let caller = decision_authority.owner.caller;
        self.sleep_one_for_capacity(scope)?;
        self.dispatch
            .reserve_admission(
                worker.clone(),
                DispatchRun {
                    run_id: operation,
                    agent_id: worker.agent_id,
                    prompt: String::new(),
                    started_at: Utc::now(),
                    ended_at: None,
                    status: RunStatus::Preparing,
                },
                DispatchBinding {
                    run_id: operation,
                    caller,
                    worker: WorkerRef {
                        session_id: worker.session_id,
                        agent_id: worker.agent_id,
                    },
                },
                AgentAdmissionReservation {
                    operation_id: operation,
                    semantic_key: semantic_key.to_owned(),
                    credential_provenance: DispatchCredentialProvenance::DaemonMintedEphemeral,
                },
            )
            .map_err(map_dispatch_storage_error)?;
        self.mcp_callers.insert(
            credential.clone(),
            McpCaller {
                runtime: authorization.runtime.clone(),
                operation,
                child: None,
            },
        );
        if let Err(error) = crate::usecase::orchestration::resume_with_semantic(
            &mut self.coordinator,
            &mut self.registry,
            &authorization,
            &request,
            self.geometry,
            &mut *self.store,
            &mut *self.pty,
            Some(credential.clone()),
            semantic_key.to_owned(),
            &superseded,
        ) {
            self.rollback_uncommitted_admission(operation, &credential, &authorization.runtime);
            return Err(map_orchestration_error(error));
        }
        self.commit_admission(operation, &credential, &authorization.runtime)?;
        Ok(AgentAdmission {
            operation_id: operation.to_string(),
            revision: 1,
            runtime: authorization.runtime.clone(),
            terminal,
            continuation: Some(target.continuation),
            resume_relation: Some(AgentResumeRelation {
                source: target.source,
                replacement_runtime: authorization.runtime.agent_runtime_id,
                replacement_terminal: authorization.runtime.terminal.clone(),
            }),
            completed: false,
            semantic_digest: Some(agent_operation_digest(semantic_key)),
        })
    }

    #[allow(clippy::too_many_lines)] // Admission atomically fences launch, caller registration, and replay state.
    pub(super) fn admit(
        &mut self,
        operation_id: &str,
        intent: &AgentLaunchIntent,
        scope: &dyn SessionScopeResolver,
        launch_semantic: &str,
        context: AgentLaunchContext,
    ) -> Result<AgentAdmission, ProtocolError> {
        let profile_id = intent
            .profile
            .clone()
            .unwrap_or_else(|| self.default_profile.clone());
        self.registry
            .profile(&profile_id)
            .map_err(|_| ProtocolError::new(ErrorCode::InvalidArgument, "unknown agent profile"))?;
        let operation = OperationId::parse(operation_id).map_err(|_| {
            ProtocolError::new(
                ErrorCode::InvalidArgument,
                "agent operation id must be a canonical operation identifier",
            )
        })?;
        let semantic_digest = agent_operation_digest(launch_semantic);
        if let Some(existing) = self
            .dispatch
            .admission(operation)
            .map_err(map_dispatch_storage_error)?
        {
            return Err(if existing.semantic_key == launch_semantic {
                ProtocolError::new(
                    ErrorCode::OwnershipUnknown,
                    "agent admission is incomplete and cannot be spawned again",
                )
            } else {
                ProtocolError::new(
                    ErrorCode::IdempotencyConflict,
                    "operation id was reused with a different agent launch",
                )
            });
        }
        if self
            .dispatch
            .run(operation)
            .map_err(map_dispatch_storage_error)?
            .is_some()
        {
            return Err(ProtocolError::new(
                ErrorCode::OwnershipUnknown,
                "legacy agent admission is incomplete and cannot be spawned again",
            ));
        }
        let resolved = scope
            .resolve_available_scope(intent.workspace, intent.session)
            .map_err(map_scope_error)?;
        let terminal = TerminalRef {
            daemon_generation: self.active_generation()?,
            terminal_id: TerminalId::new(),
            workspace_id: intent.workspace,
            session_id: intent.session,
            worktree_id: resolved.worktree_id,
        };
        let runtime = AgentRuntimeRef::new(AgentRuntimeId::new(), terminal.clone(), intent.session)
            .expect("terminal and runtime session are constructed from the same intent");
        let fence = CompletionFence {
            workspace_id: intent.workspace,
            session_id: intent.session,
            operation_id: operation,
            owner_daemon_generation: self.active_generation()?,
            execution_attempt: 1,
            lifecycle_attempt: 1,
            expected_revision: 0,
        };
        let queued = self
            .dispatch
            .queued_prompt(intent.workspace, intent.session)
            .map_err(map_dispatch_storage_error)?;
        let selected_model = match &intent.model {
            Some(model) if model.as_str() != "default" => {
                let workspace_root = scope
                    .resolve_available_scope(intent.workspace, None)
                    .map_err(map_scope_error)?
                    .working_directory;
                if !crate::usecase::agent_ipc::WorkspaceAgentConfig::read(&workspace_root)
                    .allows(profile_id.as_str(), model.as_str())
                {
                    return Err(ProtocolError::new(
                        ErrorCode::InvalidArgument,
                        "model is not allowed by workspace agent configuration",
                    ));
                }
                model.clone()
            }
            _ => ModelSelector::new("default").expect("literal model selector is canonical"),
        };
        let request = LaunchRequest {
            profile_id: profile_id.clone(),
            mode: LaunchMode::Interactive,
            model: (selected_model.as_str() != "default").then(|| selected_model.clone()),
            resume: false,
            provider_resume: None,
            initial_prompt: queued.as_ref().map(|item| item.prompt.clone()),
            scope: LaunchScope {
                workspace_id: intent.workspace,
                session_id: intent.session,
                worktree_id: resolved.worktree_id,
            },
            required_capabilities: [AgentCapability::McpWiring, AgentCapability::SystemPrompt]
                .into_iter()
                .collect(),
        };
        let credential = OperationId::new().to_string();
        // Agent identities survive dispatch-run retention. Capture existence
        // before upsert so an adopted legacy identity or a collected history
        // cannot be mistaken for a freshly minted Agent.
        let existing_agents = self
            .dispatch
            .agents()
            .map_err(map_dispatch_storage_error)?
            .into_iter()
            .map(|agent| agent.agent_id)
            .collect::<BTreeSet<_>>();
        let mut worker = self
            .dispatch
            .upsert_agent_by_runtime_model(
                intent.workspace,
                intent.session,
                profile_id,
                selected_model,
            )
            .map_err(map_dispatch_storage_error)?;
        let root_has_prior_conversation = intent.session.is_none()
            && (self
                .dispatch
                .runs()
                .map_err(map_dispatch_storage_error)?
                .iter()
                .any(|run| run.agent_id == worker.agent_id)
                || self.coordinator.records().any(|record| {
                    record
                        .launch_provenance
                        .as_ref()
                        .and_then(|provenance| provenance.agent_id)
                        == Some(worker.agent_id)
                }));
        if !self.peer_is_stopped_except(worker.agent_id, None)? || root_has_prior_conversation {
            // Ordinary launches must not steal a live peer's identity, and a
            // fresh root Director must never steal an exited Director's
            // mailbox, session ownership, or exact-resume identity.
            worker.agent_id = AgentId::new();
        }
        let fresh_identity = !existing_agents.contains(&worker.agent_id);
        let provenance =
            self.provenance_for_agent(worker.agent_id, context.origin(operation), fresh_identity)?;
        worker.status = AgentStatus::Starting;
        worker.current_run = Some(operation);
        // A delayed delegation carries the authenticated parent in its durable
        // prompt slot. Ordinary interactive launches retain the historical
        // self-binding used for a top-level conversation.
        let caller = queued
            .as_ref()
            .and_then(|item| item.caller.clone())
            .unwrap_or(CallerRef {
                session_id: worker.session_id,
                agent_id: worker.agent_id,
            });
        let authorization = RuntimeAuthorization {
            runtime,
            operation: fence,
            mcp_allowed: true,
            launch_provenance: Some(provenance),
            user_decision_owner: Some(UserDecisionOwner {
                workspace_id: intent.workspace,
                session_id: worker.session_id,
                caller: caller.clone(),
                run_id: operation,
            }),
            user_decision_owner_aliases: Vec::new(),
        };
        self.sleep_one_for_capacity(scope)?;
        self.dispatch
            .reserve_admission_for_workspace(
                intent.workspace,
                worker.clone(),
                DispatchRun {
                    run_id: operation,
                    agent_id: worker.agent_id,
                    prompt: String::new(),
                    started_at: Utc::now(),
                    ended_at: None,
                    status: RunStatus::Preparing,
                },
                DispatchBinding {
                    run_id: operation,
                    caller,
                    worker: WorkerRef {
                        session_id: worker.session_id,
                        agent_id: worker.agent_id,
                    },
                },
                AgentAdmissionReservation {
                    operation_id: operation,
                    semantic_key: launch_semantic.to_owned(),
                    credential_provenance: DispatchCredentialProvenance::DaemonMintedEphemeral,
                },
            )
            .map_err(map_dispatch_storage_error)?;
        if queued.is_some() {
            self.dispatch
                .consume_prompt(intent.workspace, intent.session)
                .map_err(map_dispatch_storage_error)?;
        }
        self.mcp_callers.insert(
            credential.clone(),
            McpCaller {
                runtime: authorization.runtime.clone(),
                operation,
                child: None,
            },
        );
        if let Err(error) = crate::usecase::orchestration::launch_with_semantic(
            &mut self.coordinator,
            &mut self.registry,
            &authorization,
            &request,
            self.geometry,
            &mut *self.store,
            &mut *self.pty,
            Some(credential.clone()),
            launch_semantic.to_owned(),
        ) {
            self.rollback_uncommitted_admission(operation, &credential, &authorization.runtime);
            return Err(map_orchestration_error(error));
        }
        self.commit_admission(operation, &credential, &authorization.runtime)?;
        Ok(AgentAdmission {
            operation_id: operation_id.to_owned(),
            revision: 1,
            runtime: authorization.runtime.clone(),
            terminal,
            continuation: self
                .coordinator
                .record_for(&authorization.runtime)
                .ok()
                .and_then(|record| record.continuation),
            resume_relation: None,
            completed: false,
            semantic_digest: Some(semantic_digest),
        })
    }

    /// Release the ephemeral caller and fail both reservations after an
    /// unsuccessful launch. Preserve the original launch failure if cleanup fails.
    fn rollback_uncommitted_admission(
        &mut self,
        operation: OperationId,
        credential: &str,
        runtime: &AgentRuntimeRef,
    ) {
        self.mcp_callers.remove(credential);
        let _ = self
            .coordinator
            .fail_reserved_launch(runtime, &mut *self.store);
        let _ = self.dispatch.fail_admission(operation);
    }

    pub(super) fn commit_admission(
        &mut self,
        operation: OperationId,
        credential: &str,
        runtime: &AgentRuntimeRef,
    ) -> Result<(), ProtocolError> {
        let committed = matches!(self.dispatch.commit_admission(operation), Ok(true));
        self.finish_admission_commit(operation, credential, runtime, committed)
    }

    pub(super) fn finish_admission_commit(
        &mut self,
        operation: OperationId,
        credential: &str,
        runtime: &AgentRuntimeRef,
        committed: bool,
    ) -> Result<(), ProtocolError> {
        if committed {
            return Ok(());
        }
        let compensation =
            self.coordinator
                .compensate_after_spawn(runtime, &mut *self.store, &mut *self.pty);
        self.mcp_callers.remove(credential);
        let _ = self.dispatch.fail_admission(operation);
        Err(map_runtime_error(compensation))
    }
}
