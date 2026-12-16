//! Agent の起動・再開・daemon 再起動をまたぐ復帰。

use anyhow::Result;

use super::dispatch_operation_id;
use super::{
    AgentAdmission, AgentCapability, AgentId, AgentIntegrationRevision, AgentLaunchIntent,
    AgentPhase, AgentReadinessPreflight, AgentResumeTarget, AgentRuntime, AgentRuntimeRef,
    BTreeSet, DaemonRestartAgent, DaemonRestartAgentPlan, DaemonRestartInterruptionError,
    DaemonRestartResumeOptions, ErrorCode, OperationId, ProtocolError, ProviderCaptureProvenance,
    ProviderKind, ProviderResumeReason, ResumePrompt, SessionScopeResolver,
    daemon_restart_resume_semantic_key, expected_integration_revisions,
    holds_live_or_unknown_agent, is_resume_source_state, map_dispatch_storage_error,
    map_runtime_error, provider_matches_profile, repair_resume_semantic_key, resume_semantic_key,
    resume_target, semantic_key,
};

impl AgentRuntime {
    /// Captures the current immutable launch facts needed for an owner-external
    /// readiness probe. Replays need no new process and therefore return none.
    pub fn prepare_launch_readiness(
        &self,
        operation_id: &str,
        intent: &AgentLaunchIntent,
    ) -> Result<Option<AgentReadinessPreflight>, ProtocolError> {
        let semantic = semantic_key(intent);
        if let Some(existing) = self.operations.get(operation_id) {
            if existing.conflicts_with(&semantic) {
                return Err(ProtocolError::new(
                    ErrorCode::IdempotencyConflict,
                    "operation id was reused with a different agent launch",
                ));
            }
            return Ok(None);
        }
        OperationId::parse(operation_id).map_err(|_| {
            ProtocolError::new(
                ErrorCode::InvalidArgument,
                "agent operation id must be a canonical operation identifier",
            )
        })?;
        let profile = intent
            .profile
            .clone()
            .unwrap_or_else(|| self.default_profile.clone());
        self.readiness_ticket(profile).map(Some)
    }

    /// Refuses a launch admitted with a signed-out CLI when a prompt is queued
    /// for its scope. Such a launch would type the prompt into the provider's
    /// login screen and consume it. Call it under the same owner lock as the
    /// admission, so a prompt queued while the probe ran is still observed.
    pub fn refuse_queued_prompt_for_signed_out_launch(
        &self,
        intent: &AgentLaunchIntent,
    ) -> Result<(), ProtocolError> {
        let queued = self
            .dispatch
            .queued_prompt(intent.workspace, intent.session)
            .map_err(map_dispatch_storage_error)?;
        if queued.is_some() {
            return Err(ProtocolError::new(
                ErrorCode::Unavailable,
                super::AGENT_CLI_SIGNED_OUT,
            ));
        }
        Ok(())
    }

    /// Captures the provider and owner generation for one exact resume without
    /// invoking an adapter or mutating durable state.
    pub fn prepare_resume_readiness(
        &self,
        operation_id: &str,
        target: &AgentResumeTarget,
    ) -> Result<Option<AgentReadinessPreflight>, ProtocolError> {
        let semantic = resume_semantic_key(target);
        self.prepare_resume_readiness_for(operation_id, target, &semantic)
    }

    /// Reject invalid turns and unsupported providers before readiness or spawn.
    pub fn prepare_headless_resume_readiness(
        &self,
        operation_id: &str,
        target: &AgentResumeTarget,
        prompt: &str,
    ) -> Result<Option<AgentReadinessPreflight>, ProtocolError> {
        if prompt.trim().is_empty() || prompt.contains('\0') {
            return Err(ProtocolError::new(
                ErrorCode::InvalidArgument,
                "headless resume prompt must be non-empty and contain no NUL",
            ));
        }
        let semantic =
            usagi_core::infrastructure::ipc::agent_headless_resume_semantic_key(target, prompt);
        let ticket = self.prepare_resume_readiness_for(operation_id, target, &semantic)?;
        if prompt == "-"
            && ticket
                .as_ref()
                .is_some_and(|ticket| ticket.product() == "codex")
        {
            return Err(ProtocolError::new(
                ErrorCode::InvalidArgument,
                "Codex treats a single dash as stdin; supply a literal prompt",
            ));
        }
        if ticket.as_ref().is_some_and(|ticket| {
            !ticket
                .capabilities
                .contains(&AgentCapability::HeadlessResume)
        }) {
            return Err(ProtocolError::new(
                ErrorCode::InvalidArgument,
                "agent profile does not support headless conversation resume",
            ));
        }
        Ok(ticket)
    }

    /// Readiness preflight for the repair-only revision migration semantic.
    pub fn prepare_current_integration_resume_readiness(
        &self,
        operation_id: &str,
        target: &AgentResumeTarget,
        expected_revision: u32,
    ) -> Result<Option<AgentReadinessPreflight>, ProtocolError> {
        let semantic = repair_resume_semantic_key(target, expected_revision);
        self.prepare_resume_readiness_for(operation_id, target, &semantic)
    }

    pub fn prepare_daemon_restart_resume_readiness(
        &self,
        operation_id: &str,
        target: &AgentResumeTarget,
        options: DaemonRestartResumeOptions,
    ) -> Result<Option<AgentReadinessPreflight>, ProtocolError> {
        let semantic = daemon_restart_resume_semantic_key(target, options);
        self.prepare_resume_readiness_for(operation_id, target, &semantic)
    }

    pub(super) fn prepare_resume_readiness_for(
        &self,
        operation_id: &str,
        target: &AgentResumeTarget,
        semantic: &str,
    ) -> Result<Option<AgentReadinessPreflight>, ProtocolError> {
        if let Some(existing) = self.operations.get(operation_id) {
            if existing.conflicts_with(semantic) {
                return Err(ProtocolError::new(
                    ErrorCode::IdempotencyConflict,
                    "operation id was reused with a different agent resume",
                ));
            }
            return Ok(None);
        }
        OperationId::parse(operation_id).map_err(|_| {
            ProtocolError::new(
                ErrorCode::InvalidArgument,
                "agent resume operation id must be canonical",
            )
        })?;
        let record = self
            .coordinator
            .records()
            .find(|record| record.runtime.agent_runtime_id == target.runtime_id)
            .ok_or_else(|| {
                ProtocolError::new(ErrorCode::StaleTarget, "agent resume target is stale")
            })?;
        self.readiness_ticket(record.launch.plan.profile_id.clone())
            .map(Some)
    }

    /// Admits only if the facts observed before readiness are still current.
    /// All ordinary generation, scope, concurrency, executable, and idempotency
    /// checks still run after this comparison and before reservation/spawn.
    pub fn launch_after_readiness(
        &mut self,
        operation_id: &str,
        intent: &AgentLaunchIntent,
        scope: &dyn SessionScopeResolver,
        preflight: Option<&AgentReadinessPreflight>,
    ) -> Result<AgentAdmission, ProtocolError> {
        self.launch_from_after_readiness(
            operation_id,
            intent,
            scope,
            preflight,
            super::AgentLaunchContext::new(
                usagi_core::domain::agent::AgentLaunchSource::Manual,
                usagi_core::domain::agent::AgentLaunchEntry::Agent,
            ),
        )
    }

    /// Launch with connection evidence captured at the daemon boundary.
    pub fn launch_from_after_readiness(
        &mut self,
        operation_id: &str,
        intent: &AgentLaunchIntent,
        scope: &dyn SessionScopeResolver,
        preflight: Option<&AgentReadinessPreflight>,
        context: super::AgentLaunchContext,
    ) -> Result<AgentAdmission, ProtocolError> {
        let current = self.prepare_launch_readiness(operation_id, intent)?;
        self.validate_readiness(preflight, current.as_ref())?;
        self.launch_from(operation_id, intent, scope, context)
    }

    /// Exact-resume counterpart of [`Self::launch_after_readiness`].
    pub fn resume_exact_after_readiness(
        &mut self,
        operation_id: &str,
        target: &AgentResumeTarget,
        scope: &dyn SessionScopeResolver,
        preflight: Option<&AgentReadinessPreflight>,
    ) -> Result<AgentAdmission, ProtocolError> {
        let current = self.prepare_resume_readiness(operation_id, target)?;
        self.validate_readiness(preflight, current.as_ref())?;
        self.resume_exact(operation_id, target, scope)
    }

    /// Resume with audit context derived by the authenticated daemon boundary.
    #[allow(clippy::too_many_arguments)] // Keep the exact target and readiness ticket separate from trusted origin metadata.
    pub fn resume_from_after_readiness(
        &mut self,
        operation_id: &str,
        target: &AgentResumeTarget,
        scope: &dyn SessionScopeResolver,
        preflight: Option<&AgentReadinessPreflight>,
        context: super::AgentLaunchContext,
    ) -> Result<AgentAdmission, ProtocolError> {
        let current = self.prepare_resume_readiness(operation_id, target)?;
        self.validate_readiness(preflight, current.as_ref())?;
        self.resume_exact_from(operation_id, target, scope, context)
    }

    /// Executes a headless turn after the owner-external readiness probe.
    #[allow(clippy::too_many_arguments)] // The exact source, new turn, readiness evidence, and authenticated origin are independently fenced.
    pub fn resume_headless_from_after_readiness(
        &mut self,
        operation_id: &str,
        target: &AgentResumeTarget,
        prompt: &str,
        scope: &dyn SessionScopeResolver,
        preflight: Option<&AgentReadinessPreflight>,
        context: super::AgentLaunchContext,
    ) -> Result<AgentAdmission, ProtocolError> {
        let current = self.prepare_headless_resume_readiness(operation_id, target, prompt)?;
        self.validate_readiness(preflight, current.as_ref())?;
        self.resume_exact_with_prompt_from(operation_id, target, scope, context, Some(prompt))
    }

    /// Repair-only resume counterpart. The readiness ticket is taken from the
    /// current adapter while `target` continues to fence the old durable source.
    pub fn resume_with_current_integration_after_readiness(
        &mut self,
        operation_id: &str,
        target: &AgentResumeTarget,
        expected_revision: u32,
        scope: &dyn SessionScopeResolver,
        preflight: Option<&AgentReadinessPreflight>,
    ) -> Result<AgentAdmission, ProtocolError> {
        self.resume_with_current_integration_from_after_readiness(
            operation_id,
            target,
            expected_revision,
            scope,
            preflight,
            super::AgentLaunchContext::new(
                usagi_core::domain::agent::AgentLaunchSource::Manual,
                usagi_core::domain::agent::AgentLaunchEntry::IntegrationRepair,
            ),
        )
    }

    /// Preserve the actual initiator when daemon restart also migrates the
    /// provider integration revision.
    #[allow(clippy::too_many_arguments)] // Exact repair fences and trusted audit context remain separate.
    pub fn resume_with_current_integration_from_after_readiness(
        &mut self,
        operation_id: &str,
        target: &AgentResumeTarget,
        expected_revision: u32,
        scope: &dyn SessionScopeResolver,
        preflight: Option<&AgentReadinessPreflight>,
        context: super::AgentLaunchContext,
    ) -> Result<AgentAdmission, ProtocolError> {
        let current = self.prepare_current_integration_resume_readiness(
            operation_id,
            target,
            expected_revision,
        )?;
        self.validate_readiness(preflight, current.as_ref())?;
        self.resume_with_current_integration_from(
            operation_id,
            target,
            expected_revision,
            scope,
            context,
        )
    }

    /// Resumes the exact interrupted conversation with the restart's persisted
    /// continuation policy after validating the owner-external readiness proof.
    pub fn resume_after_daemon_restart(
        &mut self,
        operation_id: &str,
        target: &AgentResumeTarget,
        options: DaemonRestartResumeOptions,
        scope: &dyn SessionScopeResolver,
        preflight: Option<&AgentReadinessPreflight>,
    ) -> Result<AgentAdmission, ProtocolError> {
        let operation = OperationId::parse(operation_id).map_err(|_| dispatch_operation_id())?;
        let current =
            self.prepare_daemon_restart_resume_readiness(operation_id, target, options)?;
        self.validate_readiness(preflight, current.as_ref())?;
        let semantic = daemon_restart_resume_semantic_key(target, options);
        if let Some(existing) = self.operations.get(operation_id) {
            return existing.outcome.clone();
        }
        let context = super::AgentLaunchContext::new(
            usagi_core::domain::agent::AgentLaunchSource::Daemon,
            usagi_core::domain::agent::AgentLaunchEntry::DaemonRestart,
        );
        let outcome = self.admit_resume_exact(
            operation,
            target,
            &semantic,
            scope,
            options.integration_revision,
            Some(context.origin(operation)),
            options
                .continue_work
                .then_some(ResumePrompt::Interactive("continue")),
        );
        self.remember_operation(operation_id, Some(&semantic), outcome.clone());
        outcome
    }

    /// Admits one Agent launch.  The same producer `operation_id` with the same
    /// intent returns the same admission (no second spawn); the same id with a
    /// different intent is a typed idempotency conflict.
    pub fn launch(
        &mut self,
        operation_id: &str,
        intent: &AgentLaunchIntent,
        scope: &dyn SessionScopeResolver,
    ) -> Result<AgentAdmission, ProtocolError> {
        self.launch_from(
            operation_id,
            intent,
            scope,
            super::AgentLaunchContext::new(
                usagi_core::domain::agent::AgentLaunchSource::Manual,
                usagi_core::domain::agent::AgentLaunchEntry::Agent,
            ),
        )
    }

    /// Launch with connection evidence captured at the daemon boundary.
    pub fn launch_from(
        &mut self,
        operation_id: &str,
        intent: &AgentLaunchIntent,
        scope: &dyn SessionScopeResolver,
        context: super::AgentLaunchContext,
    ) -> Result<AgentAdmission, ProtocolError> {
        let semantic_key = semantic_key(intent);
        if let Some(existing) = self.operations.get(operation_id) {
            if existing.conflicts_with(&semantic_key) {
                return Err(ProtocolError::new(
                    ErrorCode::IdempotencyConflict,
                    "operation id was reused with a different agent launch",
                ));
            }
            return existing.outcome.clone();
        }
        let outcome = self.admit(operation_id, intent, scope, &semantic_key, context);
        self.remember_operation(operation_id, Some(&semantic_key), outcome.clone());
        outcome
    }

    /// Plans an exact, machine-wide stop/resume set for daemon replacement.
    ///
    /// Every process that can still be an Agent owner must be represented by a
    /// resumable target. The plan is effect-free; the same selection is checked
    /// again inside the rollover active-control barrier before any process is
    /// interrupted.
    pub fn plan_daemon_restart_agents(
        &self,
        expected: &[AgentIntegrationRevision],
        force: bool,
    ) -> Result<DaemonRestartAgentPlan, ProtocolError> {
        let expected = expected_integration_revisions(expected)?;
        let records = self.coordinator.records().collect::<Vec<_>>();
        let failed = self.failed_dispatch_ids().unwrap_or_default();
        if records.iter().any(|record| {
            holds_live_or_unknown_agent(record.state)
                && !matches!(
                    record.state,
                    crate::usecase::runtime::RuntimeState::Reserved
                        | crate::usecase::runtime::RuntimeState::Running
                )
        }) {
            return Err(ProtocolError::new(
                ErrorCode::OwnershipUnknown,
                "an Agent process has ownership-unknown state; no Agent was stopped",
            ));
        }
        let mut agents = records
            .iter()
            .filter(|record| {
                matches!(
                    record.state,
                    crate::usecase::runtime::RuntimeState::Reserved
                        | crate::usecase::runtime::RuntimeState::Running
                ) && record.superseded_by.is_none()
            })
            .map(|record| {
                let expected_revision = expected
                    .get(record.launch.plan.profile_id.as_str())
                    .copied()
                    .ok_or_else(|| {
                        ProtocolError::new(
                            ErrorCode::InvalidArgument,
                            "a live Agent profile has no current integration revision",
                        )
                    })?;
                let (available, reason) = Self::resume_source_metadata_availability(record, &records);
                let target = resume_target(record).filter(|_| available).ok_or_else(|| {
                    ProtocolError::new(
                        ErrorCode::Busy,
                        format!(
                            "a live {} Agent (session {}, runtime {}) has no exact provider resume metadata ({reason:?}); \
                             no Agent was stopped. Retry after its next prompt/tool lifecycle hook; \
                             if its launch predates session capture, exit and reopen that Agent once",
                            record.launch.plan.profile_id.as_str(),
                            record.runtime.session_id.map_or_else(|| "root".to_owned(), |id| id.to_string()),
                            record.runtime.agent_runtime_id,
                        ),
                    )
                })?;
                let phase = self.record_phase(record, &failed).1;
                if !force && phase == AgentPhase::Running {
                    return Err(ProtocolError::new(
                        ErrorCode::Busy,
                        "an Agent is running a prompt or tool; retry with --force to interrupt it",
                    ));
                }
                Ok(DaemonRestartAgent {
                    runtime: record.runtime.clone(),
                    target,
                    profile_id: record.launch.plan.profile_id.clone(),
                    expected_revision,
                    phase,
                })
            })
            .collect::<Result<Vec<_>, _>>()?;
        agents.sort_by_key(|item| item.runtime.agent_runtime_id.as_str());
        let selected = agents
            .iter()
            .map(|item| item.runtime.agent_runtime_id)
            .collect::<BTreeSet<_>>();
        if self
            .mcp_callers
            .values()
            .any(|caller| !selected.contains(&caller.runtime.agent_runtime_id))
        {
            return Err(ProtocolError::new(
                ErrorCode::OwnershipUnknown,
                "daemon-provisioned MCP authority cannot be matched to a live Agent; no Agent was stopped",
            ));
        }
        Ok(DaemonRestartAgentPlan { agents })
    }

    /// Interrupts the exact plan revalidated inside the rollover barrier.
    pub fn interrupt_agents_for_daemon_restart(
        &mut self,
        expected: &[AgentIntegrationRevision],
        selected: &[AgentRuntimeRef],
        force: bool,
    ) -> Result<DaemonRestartAgentPlan, Box<DaemonRestartInterruptionError>> {
        let plan = self
            .plan_daemon_restart_agents(expected, force)
            .map_err(DaemonRestartInterruptionError::before_effect)
            .map_err(Box::new)?;
        let mut planned = plan
            .agents
            .iter()
            .map(|item| item.runtime.clone())
            .collect::<Vec<_>>();
        let mut requested = selected.to_vec();
        planned.sort_by_key(|runtime| runtime.agent_runtime_id.as_str());
        requested.sort_by_key(|runtime| runtime.agent_runtime_id.as_str());
        if requested.len() != selected.len() || requested != planned {
            return Err(Box::new(DaemonRestartInterruptionError::before_effect(
                ProtocolError::new(
                    ErrorCode::StaleTarget,
                    "live Agent selection changed before daemon handoff; no Agent was stopped",
                ),
            )));
        }
        let runtime_ids = plan
            .agents
            .iter()
            .map(|item| item.runtime.agent_runtime_id.as_str())
            .collect();
        if let Err(error) =
            self.coordinator
                .interrupt_agents(&runtime_ids, &mut *self.store, &mut *self.pty)
        {
            let stopped = self
                .coordinator
                .records()
                .filter(|record| {
                    runtime_ids.contains(&record.runtime.agent_runtime_id.as_str())
                        && record.state == crate::usecase::runtime::RuntimeState::Exited
                })
                .map(|record| record.runtime.agent_runtime_id.as_str())
                .collect::<BTreeSet<_>>();
            self.clear_daemon_restart_authority(&stopped);
            return Err(Box::new(DaemonRestartInterruptionError {
                error: map_runtime_error(error),
                interrupted: DaemonRestartAgentPlan {
                    agents: plan
                        .agents
                        .into_iter()
                        .filter(|agent| stopped.contains(&agent.runtime.agent_runtime_id.as_str()))
                        .collect(),
                },
            }));
        }
        self.clear_daemon_restart_authority(&runtime_ids);
        Ok(plan)
    }

    /// Whether rollback/recovery must resume one source from a durable daemon
    /// restart transaction.
    ///
    /// A transaction is persisted before interruption, so a pre-effect crash
    /// can leave entries whose exact original runtime is still live. Those
    /// entries are already recovered and must not be sent through the non-live
    /// exact-resume path. An entry whose exact runtime record no longer exists
    /// (pruned or evicted after an operator relaunched the session) can never
    /// be resumed either; reporting it as stale would retry the transaction
    /// forever and block every later daemon stop/restart. The exact record
    /// lookup fails only for such a missing record: plan items are cloned from
    /// `record.runtime`, which never changes after launch, so a same-id fence
    /// mismatch cannot hide a resumable source. Likewise, once the source's
    /// Agent identity already has another non-terminal run (the operator
    /// relaunched or resumed it by hand), exact resume would refuse with "peer
    /// runtime already exists" forever; that Agent is already running again.
    /// An exact replacement which durably spawned also completes the source,
    /// even if its final turn exited before progress was saved. Every other
    /// state is left to that path's full fences.
    #[must_use]
    pub fn daemon_restart_restore_needed(&self, runtime: &AgentRuntimeRef) -> bool {
        let Ok(record) = self.coordinator.record_for(runtime) else {
            return false;
        };
        if matches!(
            record.state,
            crate::usecase::runtime::RuntimeState::Reserved
                | crate::usecase::runtime::RuntimeState::Running
        ) {
            return false;
        }
        if let (Some(replacement_id), Some(source_id), Some(continuation)) = (
            record.superseded_by,
            record.resume_source,
            record.continuation,
        ) && self.coordinator.records().any(|replacement| {
            use crate::usecase::runtime::DurableOperationOutcome;
            replacement.runtime.agent_runtime_id == replacement_id
                && replacement.resumed_from == Some(source_id)
                && replacement.continuation == Some(continuation)
                && replacement.launch.request.scope == record.launch.request.scope
                && matches!(
                    replacement.outcome,
                    DurableOperationOutcome::ResumeSucceeded
                        | DurableOperationOutcome::Completed
                        | DurableOperationOutcome::ExitUnavailable
                )
        }) {
            // A later generation would use integration-repair semantics while
            // an old-owner rollback used the original integration. A committed
            // spawn closes this pending item; replaying its operation under the
            // new semantic key would strand that completed item in a conflict.
            return false;
        }
        let source = record.operation.operation_id;
        // A storage failure is not proof of a live peer: leave the entry to the
        // resume path, which reports that failure and retries.
        !self
            .dispatch
            .binding(source)
            .ok()
            .flatten()
            .is_some_and(|binding| {
                self.peer_is_stopped_except(binding.worker.agent_id, Some(source))
                    .is_ok_and(|stopped| !stopped)
            })
    }

    pub(super) fn clear_daemon_restart_authority(&mut self, runtime_ids: &BTreeSet<String>) {
        self.clear_runtime_tracking(runtime_ids);
    }

    /// Starts a new daemon-owned runtime for one exact interrupted source. This
    /// never reattaches the old PTY and never falls back to provider-global
    /// "last" semantics.
    pub fn resume_exact(
        &mut self,
        operation_id: &str,
        target: &AgentResumeTarget,
        scope: &dyn SessionScopeResolver,
    ) -> Result<AgentAdmission, ProtocolError> {
        self.resume_exact_from(
            operation_id,
            target,
            scope,
            super::AgentLaunchContext::new(
                usagi_core::domain::agent::AgentLaunchSource::Manual,
                usagi_core::domain::agent::AgentLaunchEntry::SessionResume,
            ),
        )
    }

    /// Record the actual authenticated resume initiator while keeping the
    /// conversation's original creation provenance in the runtime store.
    #[allow(clippy::too_many_arguments)] // Audit context is distinct from the exact provider resume target.
    pub fn resume_exact_from(
        &mut self,
        operation_id: &str,
        target: &AgentResumeTarget,
        scope: &dyn SessionScopeResolver,
        context: super::AgentLaunchContext,
    ) -> Result<AgentAdmission, ProtocolError> {
        self.resume_exact_with_prompt_from(operation_id, target, scope, context, None)
    }

    fn resume_exact_with_prompt_from(
        &mut self,
        operation_id: &str,
        target: &AgentResumeTarget,
        scope: &dyn SessionScopeResolver,
        context: super::AgentLaunchContext,
        headless_prompt: Option<&str>,
    ) -> Result<AgentAdmission, ProtocolError> {
        let semantic_key = headless_prompt.map_or_else(
            || resume_semantic_key(target),
            |prompt| {
                usagi_core::infrastructure::ipc::agent_headless_resume_semantic_key(target, prompt)
            },
        );
        if let Some(existing) = self.operations.get(operation_id) {
            if existing.conflicts_with(&semantic_key) {
                return Err(ProtocolError::new(
                    ErrorCode::IdempotencyConflict,
                    "operation id was reused with a different agent resume",
                ));
            }
            return existing.outcome.clone();
        }
        let operation = OperationId::parse(operation_id).map_err(|_| dispatch_operation_id())?;
        let origin = context.origin(operation);
        let outcome = self.admit_resume_exact(
            operation,
            target,
            &semantic_key,
            scope,
            None,
            Some(origin),
            headless_prompt.map(ResumePrompt::Headless),
        );
        self.remember_operation(operation_id, Some(&semantic_key), outcome.clone());
        outcome
    }

    /// Resumes one interrupted source while intentionally migrating only its
    /// adapter integration revision. Provider, scope, lineage, and source
    /// incarnation remain exact; provider-global "last" semantics are never
    /// used.
    pub fn resume_with_current_integration(
        &mut self,
        operation_id: &str,
        target: &AgentResumeTarget,
        expected_revision: u32,
        scope: &dyn SessionScopeResolver,
    ) -> Result<AgentAdmission, ProtocolError> {
        self.resume_with_current_integration_from(
            operation_id,
            target,
            expected_revision,
            scope,
            super::AgentLaunchContext::new(
                usagi_core::domain::agent::AgentLaunchSource::Manual,
                usagi_core::domain::agent::AgentLaunchEntry::IntegrationRepair,
            ),
        )
    }

    #[allow(clippy::too_many_arguments)] // Keep the repair revision and authenticated initiating operation distinct.
    fn resume_with_current_integration_from(
        &mut self,
        operation_id: &str,
        target: &AgentResumeTarget,
        expected_revision: u32,
        scope: &dyn SessionScopeResolver,
        context: super::AgentLaunchContext,
    ) -> Result<AgentAdmission, ProtocolError> {
        let semantic_key = repair_resume_semantic_key(target, expected_revision);
        if let Some(existing) = self.operations.get(operation_id) {
            if !existing.matches(&semantic_key) {
                return Err(ProtocolError::new(
                    ErrorCode::IdempotencyConflict,
                    "operation id was reused with a different agent repair resume",
                ));
            }
            return existing.outcome.clone();
        }
        let operation = OperationId::parse(operation_id).map_err(|_| dispatch_operation_id())?;
        let outcome = self.admit_resume_exact(
            operation,
            target,
            &semantic_key,
            scope,
            Some(expected_revision),
            Some(context.origin(operation)),
            None,
        );
        self.remember_operation(operation_id, Some(&semantic_key), outcome.clone());
        outcome
    }

    pub(super) fn session_resume_status_from(
        &self,
        session_records: &[&crate::usecase::runtime::DurableRuntimeRecord],
        records: &[&crate::usecase::runtime::DurableRuntimeRecord],
    ) -> (bool, ProviderResumeReason) {
        if session_records
            .iter()
            .any(|record| holds_live_or_unknown_agent(record.state))
        {
            return (false, ProviderResumeReason::LiveOrOwnershipUnknown);
        }
        let mut available = 0;
        let mut reason = ProviderResumeReason::ProviderMetadataUnavailable;
        for record in session_records
            .iter()
            .copied()
            .filter(|record| is_resume_source_state(record.state))
        {
            let (candidate_available, candidate_reason) =
                self.resume_source_availability(record, records);
            available += usize::from(candidate_available);
            if reason == ProviderResumeReason::ProviderMetadataUnavailable
                && candidate_reason != ProviderResumeReason::ProviderMetadataUnavailable
            {
                reason = candidate_reason;
            }
        }
        if available == 1 {
            return (true, ProviderResumeReason::ExplicitResumeAvailable);
        }
        if available > 1 {
            return (false, ProviderResumeReason::AmbiguousProviderMetadata);
        }
        (false, reason)
    }

    /// Validates durable lineage and provider metadata independently from the
    /// installed adapter revision, which integration repair may intentionally migrate.
    pub(super) fn resume_source_metadata_availability(
        record: &crate::usecase::runtime::DurableRuntimeRecord,
        records: &[&crate::usecase::runtime::DurableRuntimeRecord],
    ) -> (bool, ProviderResumeReason) {
        let (Some(continuation), Some(_source), Some(reference)) = (
            record.continuation,
            record.resume_source,
            record.provider_resume.as_ref(),
        ) else {
            return (false, ProviderResumeReason::ProviderMetadataUnavailable);
        };
        if record.superseded_by.is_some() {
            return (false, ProviderResumeReason::SourceAlreadySuperseded);
        }
        if records.iter().any(|candidate| {
            candidate.runtime.agent_runtime_id != record.runtime.agent_runtime_id
                && candidate.continuation == Some(continuation)
                && holds_live_or_unknown_agent(candidate.state)
        }) {
            return (false, ProviderResumeReason::LiveOrOwnershipUnknown);
        }
        let capture_compatible = matches!(
            (reference.provider, reference.provenance),
            (
                ProviderKind::Claude,
                ProviderCaptureProvenance::DaemonIssued
                    | ProviderCaptureProvenance::ProviderStructured
            ) | (
                ProviderKind::Codex | ProviderKind::Agy,
                ProviderCaptureProvenance::ProviderStructured
            )
        );
        let internally_compatible = capture_compatible
            && record.launch.plan.profile_revision == reference.adapter_revision
            && record.launch.request.scope == reference.scope
            && record.runtime.terminal.workspace_id == reference.scope.workspace_id
            && record.runtime.terminal.session_id == reference.scope.session_id
            && record.runtime.terminal.worktree_id == reference.scope.worktree_id
            && provider_matches_profile(reference.provider, &record.launch.plan.profile_id);
        if internally_compatible {
            (true, ProviderResumeReason::ExplicitResumeAvailable)
        } else {
            (false, ProviderResumeReason::IncompatibleProviderMetadata)
        }
    }

    /// Re-render private launch material for explicitly compatible structured
    /// captures only. The original revision remains part of the public target
    /// fence and must match both records before admission.
    pub(super) fn compatible_resume_revision(
        &self,
        record: &crate::usecase::runtime::DurableRuntimeRecord,
    ) -> u32 {
        let captured = record.launch.plan.profile_revision;
        let Some(reference) = record.provider_resume.as_ref() else {
            return captured;
        };
        // Pin the audited destinations. A future adapter revision must
        // explicitly opt in after checking its stored launch semantics.
        let current = 8;
        if (5..current).contains(&captured)
            && reference.provenance == ProviderCaptureProvenance::ProviderStructured
            && self
                .registry
                .profile(&record.launch.plan.profile_id)
                .is_ok_and(|profile| profile.revision == current)
        {
            return current;
        }
        captured
    }

    pub(super) fn resume_source_availability(
        &self,
        record: &crate::usecase::runtime::DurableRuntimeRecord,
        records: &[&crate::usecase::runtime::DurableRuntimeRecord],
    ) -> (bool, ProviderResumeReason) {
        self.resume_source_availability_at_revision(
            record,
            records,
            self.compatible_resume_revision(record),
        )
    }

    /// Normal resume uses the captured revision; integration repair supplies
    /// the current revision while preserving the same durable source checks.
    pub(super) fn resume_source_availability_at_revision(
        &self,
        record: &crate::usecase::runtime::DurableRuntimeRecord,
        records: &[&crate::usecase::runtime::DurableRuntimeRecord],
        expected_revision: u32,
    ) -> (bool, ProviderResumeReason) {
        let (source_compatible, reason) =
            Self::resume_source_metadata_availability(record, records);
        if !source_compatible {
            return (false, reason);
        }
        let current_compatible = self
            .registry
            .profile(&record.launch.plan.profile_id)
            .is_ok_and(|profile| {
                profile.revision == expected_revision
                    && profile.capabilities.contains(&AgentCapability::Resume)
            });
        if current_compatible {
            (true, ProviderResumeReason::ExplicitResumeAvailable)
        } else {
            (false, ProviderResumeReason::IncompatibleProviderMetadata)
        }
    }

    pub(super) fn require_peer_stopped(&self, agent_id: AgentId) -> Result<(), ProtocolError> {
        self.require_peer_stopped_except(agent_id, None)
    }

    pub(super) fn require_target_stopped(
        &self,
        agent_id: AgentId,
        same_session: bool,
    ) -> Result<(), ProtocolError> {
        if same_session {
            return self.require_peer_stopped(agent_id);
        }
        if !self.peer_is_stopped_except(agent_id, None)? {
            return Err(ProtocolError::new(
                ErrorCode::Unavailable,
                "target agent runtime is still live; use session_prompt for live follow-up or session_sleep before re-dispatching",
            ));
        }
        Ok(())
    }

    pub(super) fn require_peer_stopped_except(
        &self,
        agent_id: AgentId,
        source: Option<OperationId>,
    ) -> Result<(), ProtocolError> {
        if !self.peer_is_stopped_except(agent_id, source)? {
            return Err(ProtocolError::new(
                ErrorCode::Unavailable,
                "peer runtime already exists; use agent_message for a live peer",
            ));
        }
        Ok(())
    }

    pub(super) fn peer_is_stopped_except(
        &self,
        agent_id: AgentId,
        source: Option<OperationId>,
    ) -> Result<bool, ProtocolError> {
        let runs: BTreeSet<_> = self
            .dispatch
            .runs()
            .map_err(map_dispatch_storage_error)?
            .into_iter()
            .filter(|run| run.agent_id == agent_id && Some(run.run_id) != source)
            .map(|run| run.run_id)
            .collect();
        Ok(!self.coordinator.records().any(|record| {
            runs.contains(&record.operation.operation_id)
                && !matches!(
                    record.state,
                    crate::usecase::runtime::RuntimeState::Exited
                        | crate::usecase::runtime::RuntimeState::Sleeping
                        | crate::usecase::runtime::RuntimeState::Interrupted
                        | crate::usecase::runtime::RuntimeState::Reclaimed
                        | crate::usecase::runtime::RuntimeState::SpawnFailed
                )
        }))
    }
}
