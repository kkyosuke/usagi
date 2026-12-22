//! prompt の投函と report の受理・照合。

use std::time::{Duration, Instant};

use anyhow::Result;

use super::{
    AgentId, AgentPhase, AgentRuntime, AgentRuntimeId, AgentRuntimeRef, AgentStatus, CallerRef,
    CompletionFence, DispatchBinding, ErrorCode, InboxKind, InboxMessage, McpCaller, OperationId,
    PromptDelivery, PromptMode, ProtocolError, ProviderKind, ProviderSessionId, ReportDelivery,
    RunStatus, SessionId, TerminalRef, Utc, WorkerRef, WorkspaceId, dispatch_agent_not_found,
    dispatch_binding_unavailable, durable_provider_phase, map_dispatch_storage_error,
    map_runtime_error, provider_for_profile, unknown_caller_provenance,
};

impl AgentRuntime {
    /// Accepts one agent lifecycle phase report bound to a live runtime by the
    /// daemon-owned runtime identity resolved from the reporting process group.
    ///
    /// The caller names neither a runtime, session, worktree, nor path: the
    /// credential is the only selector, and an unknown or no longer live
    /// credential is refused without recording anything.  The reported phase
    /// refines the runtime projection, and additionally the durable safe phase
    /// of provider resume metadata when that mapping cannot claim process death
    /// (see [`durable_provider_phase`]).
    pub fn report_agent_phase(
        &mut self,
        credential: &str,
        phase: AgentPhase,
    ) -> Result<(), ProtocolError> {
        self.report_agent_phase_with_session(credential, phase, None)
    }

    /// Reports a lifecycle phase and atomically refreshes the provider-owned
    /// conversation identity. Later hooks backfill a missed starting hook but
    /// cannot replace a conversation already captured by `SessionStart`.
    pub fn report_agent_phase_with_session(
        &mut self,
        credential: &str,
        phase: AgentPhase,
        native_session_id: Option<ProviderSessionId>,
    ) -> Result<(), ProtocolError> {
        self.report_hook_phase(credential, phase, native_session_id, None)
    }

    /// # Errors
    /// Returns the same identity, lifecycle and persistence errors as other phase reports.
    pub fn report_hook_phase(
        &mut self,
        credential: &str,
        phase: AgentPhase,
        native_session_id: Option<ProviderSessionId>,
        turn: Option<usagi_core::domain::session_lifecycle::HookTurn>,
    ) -> Result<(), ProtocolError> {
        if !phase.is_reportable() {
            return Err(ProtocolError::new(
                ErrorCode::InvalidArgument,
                "agent phase is not reportable",
            ));
        }
        let caller = self.mcp_callers.get(credential).cloned().ok_or_else(|| {
            ProtocolError::new(
                ErrorCode::OwnershipUnknown,
                "agent runtime credential is unknown",
            )
        })?;
        if self.mcp_caller(credential).is_none() {
            return Err(ProtocolError::new(
                ErrorCode::OwnershipUnknown,
                "agent runtime credential is not live",
            ));
        }
        let runtime_id = caller.runtime.agent_runtime_id;
        if let (Some(current), Some(report)) = (self.submitted_turns.get(&runtime_id), turn)
            && (report.started_us < current.started_us
                || (phase.turn_stopped()
                    && matches!((current.fingerprint, report.fingerprint),
                    (Some(a),Some(b)) if a != b)))
        {
            // The next user turn has already been submitted by the time this hook attached.
            return Ok(());
        }
        let durable = durable_provider_phase(phase);
        let captured = if let Some(native_session_id) = native_session_id {
            let record = self
                .coordinator
                .record_for(&caller.runtime)
                .map_err(map_runtime_error)?;
            // exec resume must never switch conversations, even on SessionStart.
            let fixed = record.launch.request.mode == super::LaunchMode::Headless
                && provider_for_profile(&record.launch.plan.profile_id)
                    == Some(ProviderKind::Codex);
            let starting = (phase == AgentPhase::Ready && !fixed)
                || (phase == AgentPhase::Running
                    && provider_for_profile(&record.launch.plan.profile_id)
                        == Some(ProviderKind::Agy));
            let existing = record.provider_resume.as_ref();
            if !starting
                && existing
                    .is_some_and(|reference| reference.native_session_id != native_session_id)
            {
                return Err(ProtocolError::new(
                    ErrorCode::StaleTarget,
                    "lifecycle hook belongs to a different provider conversation",
                ));
            }
            if (starting || existing.is_none())
                && let Some(capture_phase) = durable
            {
                self.capture_provider_session_start(
                    &caller.runtime,
                    native_session_id,
                    capture_phase,
                )?
            } else {
                false
            }
        } else {
            false
        };
        if !captured && let Some(durable) = durable {
            self.coordinator
                .record_provider_phase(&caller.runtime, durable, &mut *self.store)
                .map_err(map_runtime_error)?;
        }
        if phase == AgentPhase::Ready {
            self.submitted_turns.remove(&runtime_id);
        } else if phase == AgentPhase::Running
            && let Some(submitted) = turn
        {
            self.submitted_turns.insert(runtime_id, submitted);
        } else if phase.turn_stopped() {
            self.unreported_end_reminded.remove(&caller.operation);
        }
        self.reported_phases
            .insert(caller.runtime.agent_runtime_id, phase);
        self.note_activity(caller.runtime.agent_runtime_id);
        if phase == AgentPhase::Ended {
            self.handle_delegated_turn_ended(&caller)?;
        }
        if matches!(phase, AgentPhase::Ready | AgentPhase::Ended) {
            self.notify_unread_inbox_reports_for(
                Some(caller.runtime.agent_runtime_id),
                Instant::now(),
            );
        }
        Ok(())
    }

    pub(super) fn prompt_agent(
        &mut self,
        workspace: WorkspaceId,
        session: Option<SessionId>,
        agent_id: AgentId,
        prompt: &str,
    ) -> Result<OperationId, ProtocolError> {
        let worker = self
            .dispatch
            .agent_in_workspace(workspace, agent_id)
            .map_err(map_dispatch_storage_error)?
            .filter(|agent| agent.session_id == session)
            .ok_or_else(dispatch_agent_not_found)?;
        let run = worker.current_run.ok_or_else(dispatch_agent_not_found)?;
        self.prompt_run(run, prompt)?;
        Ok(run)
    }

    /// Sends to a running Agent PTY or records a durable next-launch prompt.
    pub fn prompt(
        &mut self,
        workspace: WorkspaceId,
        session: Option<SessionId>,
        prompt: &str,
        mode: PromptMode,
    ) -> Result<PromptDelivery, ProtocolError> {
        self.prompt_with_caller(workspace, session, prompt, mode, None)
    }

    /// Sends to a running Agent PTY or records a durable next-launch prompt,
    /// preserving authenticated caller provenance on queued child launches.
    pub fn prompt_with_caller(
        &mut self,
        workspace: WorkspaceId,
        session: Option<SessionId>,
        prompt: &str,
        mode: PromptMode,
        delegation: Option<(CallerRef, OperationId)>,
    ) -> Result<PromptDelivery, ProtocolError> {
        if prompt.trim().is_empty() {
            return Err(ProtocolError::new(
                ErrorCode::InvalidArgument,
                "prompt must not be empty",
            ));
        }
        let live_target = self
            .coordinator
            .records()
            .find(|record| {
                record.runtime.terminal.workspace_id == workspace
                    && record.runtime.session_id == session
                    && record.state == crate::usecase::runtime::RuntimeState::Running
            })
            .map(|record| {
                (
                    record.runtime.terminal.clone(),
                    record.operation.operation_id,
                )
            });
        if matches!(mode, PromptMode::Live) && live_target.is_none() {
            return Err(ProtocolError::new(
                ErrorCode::Unavailable,
                "target session has no live agent; use session_dispatch to start it or mode=queue for intentional deferred delivery",
            ));
        }
        if matches!(mode, PromptMode::Queue) && live_target.is_some() {
            return Err(ProtocolError::new(
                ErrorCode::InvalidArgument,
                "target session already has a live agent; use mode=live",
            ));
        }
        if let Some((terminal, live_run_id)) = live_target {
            if delegation.is_some() && self.run_is_terminal(live_run_id)? {
                return Err(ProtocolError::new(
                    ErrorCode::RevisionConflict,
                    "target worker already finished its delegated run; live session_prompt cannot emit a second agent_complete report. Call session_sleep and then session_dispatch to start a new tracked run",
                ));
            }
            self.submit_live_prompt(&terminal, prompt)?;
            return Ok(PromptDelivery {
                delivered_to: "live",
                queued: false,
            });
        }
        if let Some((caller, operation_id)) = delegation {
            self.dispatch
                .queue_delegated_prompt(
                    workspace,
                    session,
                    prompt.to_owned(),
                    Utc::now(),
                    caller,
                    operation_id,
                )
                .map_err(map_dispatch_storage_error)?;
            return Ok(PromptDelivery {
                delivered_to: "queue",
                queued: true,
            });
        }
        self.queue_prompt_for_next_launch(workspace, session, prompt)
    }

    /// Delivers a continuation only to the exact live operation that created
    /// it.  Session scope alone is insufficient here: a replacement agent in
    /// the same session must never receive a late decision answer.
    pub fn prompt_run(
        &mut self,
        operation: OperationId,
        prompt: &str,
    ) -> Result<PromptDelivery, ProtocolError> {
        self.prompt_run_with_activity(operation, prompt, true)
    }

    /// Delivers an automated reminder to a live operation without resetting its
    /// idle-sleep clock. Real progress resets the clock when the agent reports
    /// a lifecycle hook or when a client attaches, writes input, or delivers a
    /// non-reminder prompt.
    pub(super) fn prompt_run_without_activity(
        &mut self,
        operation: OperationId,
        prompt: &str,
    ) -> Result<PromptDelivery, ProtocolError> {
        self.prompt_run_with_activity(operation, prompt, false)
    }

    fn prompt_run_with_activity(
        &mut self,
        operation: OperationId,
        prompt: &str,
        record_activity: bool,
    ) -> Result<PromptDelivery, ProtocolError> {
        if prompt.trim().is_empty() {
            return Err(ProtocolError::new(
                ErrorCode::InvalidArgument,
                "prompt must not be empty",
            ));
        }
        let terminal = self
            .coordinator
            .records()
            .find(|record| {
                record.operation.operation_id == operation
                    && record.state == crate::usecase::runtime::RuntimeState::Running
            })
            .map(|record| record.runtime.terminal.clone())
            .ok_or_else(|| {
                ProtocolError::new(ErrorCode::Unavailable, "target agent run is no longer live")
            })?;
        self.write_live_prompt(&terminal, prompt, record_activity)?;
        Ok(PromptDelivery {
            delivered_to: "live",
            queued: false,
        })
    }

    /// Writes one complete prompt submission to a live Agent. All prompt paths
    /// use this boundary so none can leave text in the provider's input editor
    /// without the same carriage return emitted by the TUI Enter key.
    ///
    /// The text and the carriage return are separate writes with the writer's
    /// submit pause between them. Provider TUIs treat one burst of input as a
    /// paste, so a carriage return in the same burst becomes a newline in the
    /// input editor and the prompt is left unsubmitted.
    pub(super) fn submit_live_prompt(
        &mut self,
        terminal: &TerminalRef,
        prompt: &str,
    ) -> Result<(), ProtocolError> {
        self.write_live_prompt(terminal, prompt, true)
    }

    fn write_live_prompt(
        &mut self,
        terminal: &TerminalRef,
        prompt: &str,
        record_activity: bool,
    ) -> Result<(), ProtocolError> {
        let failed = |_| ProtocolError::new(ErrorCode::Unavailable, "live prompt delivery failed");
        // A prompt on its way is activity before the provider's hook reports
        // it, except for automated reminder retries that must not keep an
        // unattended agent awake indefinitely.
        if let Some(runtime) = self.coordinator.runtime_for_terminal(terminal) {
            // A headless turn consumes only the launch argument. A successful
            // PTY write cannot acknowledge delivery to an interactive editor.
            let record = self
                .coordinator
                .record_for(&runtime)
                .map_err(map_runtime_error)?;
            if record.launch.request.mode == super::LaunchMode::Headless {
                return Err(ProtocolError::new(
                    ErrorCode::Unavailable,
                    "headless turn cannot receive live prompts; resume its next inventory target after exit",
                ));
            }
            if record_activity {
                self.note_activity(runtime.agent_runtime_id);
            }
        }
        self.pty.select_terminal(terminal);
        self.pty.write_all(prompt.as_bytes()).map_err(failed)?;
        self.pty.pause_before_submit();
        self.pty.write_all(b"\r").map_err(failed)
    }

    /// Persists a prompt for the next launch even while a runtime is still
    /// recorded as live. This is reserved for internal wake delivery after a
    /// live PTY write failed; public queue mode keeps rejecting live targets.
    pub fn queue_prompt_for_next_launch(
        &mut self,
        workspace: WorkspaceId,
        session: Option<SessionId>,
        prompt: &str,
    ) -> Result<PromptDelivery, ProtocolError> {
        if prompt.trim().is_empty() {
            return Err(ProtocolError::new(
                ErrorCode::InvalidArgument,
                "prompt must not be empty",
            ));
        }
        self.dispatch
            .queue_prompt(workspace, session, prompt.to_owned(), Utc::now())
            .map_err(map_dispatch_storage_error)?;
        Ok(PromptDelivery {
            delivered_to: "queue",
            queued: true,
        })
    }

    // ACKed reports can leave the inbox while their run and binding are still retained.
    fn run_is_terminal(&self, run_id: OperationId) -> Result<bool, ProtocolError> {
        Ok(self
            .dispatch
            .run(run_id)
            .map_err(map_dispatch_storage_error)?
            .is_some_and(|run| {
                matches!(
                    run.status,
                    RunStatus::Completed | RunStatus::Failed | RunStatus::NoReport
                )
            }))
    }

    pub(super) fn synthesize_no_report(
        &mut self,
        runtime: &AgentRuntimeRef,
    ) -> Result<(), ProtocolError> {
        let fence = self
            .coordinator
            .record_for(runtime)
            .map_err(map_runtime_error)?
            .operation
            .clone();
        let run_id = fence.operation_id;
        self.unreported_end_reminded.remove(&run_id);
        let Some(binding) = self
            .dispatch
            .binding(run_id)
            .map_err(map_dispatch_storage_error)?
        else {
            return Ok(());
        };
        // A top-level / standalone Agent (including a root Director) holds a
        // self-binding and has no parent caller expecting a report. Record its
        // terminal exit without polluting its own inbox with phantom NoReport.
        if binding.caller.agent_id == binding.worker.agent_id {
            if self
                .dispatch
                .run(run_id)
                .map_err(map_dispatch_storage_error)?
                .is_some_and(|run| matches!(run.status, RunStatus::Preparing | RunStatus::Running))
            {
                self.dispatch
                    .transition_run(run_id, RunStatus::NoReport, Some(Utc::now()))
                    .map_err(map_dispatch_storage_error)?;
            }
            self.dispatch
                .transition_agent(binding.worker.agent_id, AgentStatus::Exited, None)
                .map_err(map_dispatch_storage_error)?;
            return Ok(());
        }
        // A dispatch run only accepts a report for the exact runtime fence.
        // This exit is itself reached through the fenced terminal lookup above.
        let inbox = self
            .dispatch
            .inbox(&binding.caller)
            .map_err(map_dispatch_storage_error)?;
        if inbox.iter().any(|message| message.run_id == run_id) || self.run_is_terminal(run_id)? {
            return Ok(());
        }
        let summary = "worker exited without a completion report";
        self.dispatch
            .append_inbox(
                &binding.caller,
                InboxMessage {
                    run_id,
                    from: binding.worker.clone(),
                    kind: InboxKind::NoReport,
                    summary: summary.into(),
                    result: None,
                    created_at: Utc::now(),
                    read: false,
                },
            )
            .map_err(map_dispatch_storage_error)?;
        self.dispatch
            .transition_run(run_id, RunStatus::NoReport, Some(Utc::now()))
            .map_err(map_dispatch_storage_error)?;
        self.dispatch
            .transition_agent(binding.worker.agent_id, AgentStatus::Exited, None)
            .map_err(map_dispatch_storage_error)?;
        self.wake_caller_for_report(
            &binding.caller,
            &binding.worker,
            run_id,
            InboxKind::NoReport,
            summary,
        );
        Ok(())
    }

    /// Delivers a worker report only when the supplied completion fence is the
    /// exact current runtime fence.  Late, duplicate, or wrong-generation
    /// reports are safe no-ops, preserving the single inbox delivery.
    pub fn report(
        &mut self,
        runtime: &AgentRuntimeRef,
        candidate: &CompletionFence,
        kind: InboxKind,
        summary: String,
        result: Option<usagi_core::domain::agent::StructuredResult>,
    ) -> Result<bool, ProtocolError> {
        if self.coordinator.require_outcome_owner(runtime).is_err() {
            return Ok(false);
        }
        let record = self
            .coordinator
            .record_for(runtime)
            .map_err(map_runtime_error)?;
        if !record.operation.fences(candidate)
            || !matches!(kind, InboxKind::Completed | InboxKind::Failed)
        {
            return Ok(false);
        }
        let Some(binding) = self
            .dispatch
            .binding(candidate.operation_id)
            .map_err(map_dispatch_storage_error)?
        else {
            return Ok(false);
        };
        let inbox = self
            .dispatch
            .inbox(&binding.caller)
            .map_err(map_dispatch_storage_error)?;
        if let Some(committed) = inbox
            .iter()
            .find(|message| message.run_id == candidate.operation_id)
        {
            self.reconcile_report_status(&binding, committed.kind, committed.result.as_ref())?;
            return Ok(false);
        }
        if self.run_is_terminal(candidate.operation_id)? {
            return Ok(false);
        }
        self.dispatch
            .append_inbox(
                &binding.caller,
                InboxMessage {
                    run_id: candidate.operation_id,
                    from: binding.worker.clone(),
                    kind,
                    summary,
                    result: result.clone(),
                    created_at: Utc::now(),
                    read: false,
                },
            )
            .map_err(map_dispatch_storage_error)?;
        self.reconcile_report_status(&binding, kind, result.as_ref())?;
        Ok(true)
    }

    /// Converges the registry half of a report after the inbox half committed.
    ///
    /// A retry must use the committed message kind, not the new request: the
    /// inbox write can succeed before either registry transition does. Replaying
    /// both idempotent transitions repairs that partial state without changing
    /// the first report's outcome or appending a second message.
    pub(super) fn reconcile_report_status(
        &self,
        binding: &DispatchBinding,
        kind: InboxKind,
        result: Option<&usagi_core::domain::agent::StructuredResult>,
    ) -> Result<(), ProtocolError> {
        let (run_status, agent_status) = match kind {
            InboxKind::Completed => (RunStatus::Completed, AgentStatus::Idle),
            InboxKind::Failed => (RunStatus::Failed, AgentStatus::Failed),
            InboxKind::NoReport => return Ok(()),
        };
        self.dispatch
            .reconcile_report_outcome(
                binding.run_id,
                binding.worker.agent_id,
                run_status,
                agent_status,
                Utc::now(),
                result
                    .filter(|_| kind == InboxKind::Completed)
                    .and_then(usagi_core::domain::attention::PrimaryResult::from_report),
            )
            .map_err(map_dispatch_storage_error)?;
        Ok(())
    }

    /// Authenticates and delivers a completion report from a provisioned MCP
    /// child. An optional run ID is only an assertion about the authenticated
    /// current run; it never selects a different destination.
    pub fn report_from_mcp(
        &mut self,
        credential: &str,
        requested_run: Option<OperationId>,
        kind: InboxKind,
        summary: String,
        result: Option<usagi_core::domain::agent::StructuredResult>,
    ) -> Result<ReportDelivery, ProtocolError> {
        let caller = self
            .mcp_callers
            .get(credential)
            .cloned()
            .ok_or_else(unknown_caller_provenance)?;
        if requested_run.is_some_and(|run_id| run_id != caller.operation) {
            return Err(ProtocolError::new(
                ErrorCode::OwnershipUnknown,
                "completion run does not match the authenticated worker",
            ));
        }
        let fence = self
            .coordinator
            .record_for(&caller.runtime)
            .map_err(map_runtime_error)?
            .operation
            .clone();
        let binding = self
            .dispatch
            .binding(caller.operation)
            .map_err(map_dispatch_storage_error)?
            .ok_or_else(dispatch_binding_unavailable)?;
        let delivered_to = binding.caller.clone();
        let worker = binding.worker;
        let accepted = self.report(&caller.runtime, &fence, kind, summary, result)?;
        let committed = self
            .dispatch
            .inbox(&delivered_to)
            .map_err(map_dispatch_storage_error)?
            .into_iter()
            .find(|message| message.run_id == caller.operation);
        // Inbox commit is the durable fact. The wake is only a notification:
        // a live waiting Director or Manager receives it immediately on its
        // exact PTY. Failure here never rolls back or redirects the report.
        if accepted {
            self.unreported_end_reminded.remove(&caller.operation);
        }
        if accepted && let Some(message) = committed.as_ref() {
            self.wake_caller_for_report(
                &delivered_to,
                &worker,
                message.run_id,
                message.kind,
                &message.summary,
            );
        }
        Ok(ReportDelivery {
            delivered_to,
            worker,
            accepted,
            committed,
        })
    }

    /// Guards interactive delegated workers against finishing a turn (`Stop` ->
    /// `AgentPhase::Ended`) without calling `agent_complete` / `agent_fail`.
    ///
    /// Interactive CLIs stay alive after printing their final reply, so exit-only
    /// `NoReport` synthesis never fires. On the first unreported `Ended`, nudge
    /// the worker once to report; if it ends a second turn still unreported,
    /// commit `NoReport` and wake the caller instead of stalling forever.
    fn handle_delegated_turn_ended(&mut self, caller: &McpCaller) -> Result<(), ProtocolError> {
        let run_id = caller.operation;
        let Some(binding) = self
            .dispatch
            .binding(run_id)
            .map_err(map_dispatch_storage_error)?
        else {
            return Ok(());
        };
        if binding.caller.agent_id == binding.worker.agent_id {
            return Ok(());
        }
        let active_run = self
            .dispatch
            .run(run_id)
            .map_err(map_dispatch_storage_error)?
            .is_some_and(|run| matches!(run.status, RunStatus::Preparing | RunStatus::Running));
        if !active_run {
            return Ok(());
        }
        if let Some(existing) = self
            .dispatch
            .inbox(&binding.caller)
            .map_err(map_dispatch_storage_error)?
            .into_iter()
            .find(|message| message.run_id == run_id)
        {
            self.unreported_end_reminded.remove(&run_id);
            self.reconcile_report_status(&binding, existing.kind, existing.result.as_ref())?;
            return Ok(());
        }
        let active_parents = self
            .dispatch
            .active_delegation_parents()
            .map_err(map_dispatch_storage_error)?;
        if active_parents.contains(&binding.worker.agent_id) {
            self.unreported_end_reminded.remove(&run_id);
            return Ok(());
        }
        let worker_caller = CallerRef {
            session_id: binding.worker.session_id,
            agent_id: binding.worker.agent_id,
        };
        let has_unread_child_reports = self
            .dispatch
            .inbox(&worker_caller)
            .map_err(map_dispatch_storage_error)?
            .iter()
            .any(|message| !message.read && message.from.agent_id != binding.worker.agent_id);
        if has_unread_child_reports {
            self.unreported_end_reminded.remove(&run_id);
            return Ok(());
        }
        if !self.unreported_end_reminded.contains(&run_id) {
            if self
                .prompt_run_without_activity(
                    run_id,
                    "Your turn ended without reporting back to your caller. If the delegated task is finished, call agent_complete with a summary (or agent_fail if blocked/failed). If you still need to work, continue and report when done.",
                )
                .is_ok()
            {
                self.unreported_end_reminded.insert(run_id);
            }
            return Ok(());
        }
        self.unreported_end_reminded.remove(&run_id);
        let summary = "worker ended its turn without a completion report";
        self.dispatch
            .append_inbox(
                &binding.caller,
                InboxMessage {
                    run_id,
                    from: binding.worker.clone(),
                    kind: InboxKind::NoReport,
                    summary: summary.into(),
                    result: None,
                    created_at: Utc::now(),
                    read: false,
                },
            )
            .map_err(map_dispatch_storage_error)?;
        self.dispatch
            .reconcile_report_outcome(
                run_id,
                binding.worker.agent_id,
                RunStatus::NoReport,
                AgentStatus::Idle,
                Utc::now(),
                None,
            )
            .map_err(map_dispatch_storage_error)?;
        self.wake_caller_for_report(
            &binding.caller,
            &binding.worker,
            run_id,
            InboxKind::NoReport,
            summary,
        );
        Ok(())
    }

    fn runtime_reports_session_start(&self, runtime_id: AgentRuntimeId) -> bool {
        self.coordinator
            .records()
            .find(|record| record.runtime.agent_runtime_id == runtime_id)
            .is_some_and(|record| {
                matches!(
                    provider_for_profile(&record.launch.plan.profile_id),
                    Some(ProviderKind::Claude | ProviderKind::Codex)
                )
            })
    }

    fn runtime_ready_for_wake(
        &self,
        runtime_id: AgentRuntimeId,
        require_session_start: bool,
    ) -> bool {
        match self.reported_phases.get(&runtime_id).copied() {
            Some(AgentPhase::Ready | AgentPhase::Ended) => true,
            Some(_) => false,
            None => !require_session_start || !self.runtime_reports_session_start(runtime_id),
        }
    }

    pub(super) fn live_caller_runtime(
        &self,
        workspace: WorkspaceId,
        session: Option<SessionId>,
        agent_id: AgentId,
    ) -> Option<(AgentRuntimeId, bool)> {
        let run = self
            .dispatch
            .agent_in_workspace(workspace, agent_id)
            .ok()
            .flatten()
            .filter(|agent| agent.session_id == session)
            .and_then(|worker| worker.current_run)?;
        self.coordinator
            .records()
            .find(|record| {
                record.operation.operation_id == run
                    && record.state == crate::usecase::runtime::RuntimeState::Running
            })
            .map(|record| {
                (
                    record.runtime.agent_runtime_id,
                    record.launch.request.resume,
                )
            })
    }

    pub(super) fn sanitize_wake_summary(summary: &str) -> String {
        const MAX_WAKE_SUMMARY_CHARS: usize = 200;

        let mut cleaned = String::with_capacity(summary.len().min(MAX_WAKE_SUMMARY_CHARS));
        let mut chars = summary.chars().peekable();
        let mut pending_space = false;
        let mut count = 0usize;
        let mut truncated = false;

        while let Some(ch) = chars.next() {
            if ch == '\x1b' {
                match chars.peek().copied() {
                    Some('[') => {
                        chars.next();
                        for next in chars.by_ref() {
                            if ('@'..='~').contains(&next) {
                                break;
                            }
                        }
                    }
                    Some(']') => {
                        chars.next();
                        while let Some(next) = chars.next() {
                            if next == '\x07' {
                                break;
                            }
                            if next == '\x1b' && chars.peek().copied() == Some('\\') {
                                chars.next();
                                break;
                            }
                        }
                    }
                    Some(next) if !next.is_control() => {
                        chars.next();
                    }
                    Some(_) | None => {}
                }
                continue;
            }
            if ch.is_whitespace() {
                pending_space = !cleaned.is_empty();
                continue;
            }
            if !usagi_core::domain::presentation_text::presentation_character_is_safe(ch) {
                continue;
            }
            if count + usize::from(pending_space) >= MAX_WAKE_SUMMARY_CHARS {
                truncated = true;
                break;
            }
            if pending_space {
                cleaned.push(' ');
                count += 1;
                pending_space = false;
            }
            cleaned.push(ch);
            count += 1;
        }
        if truncated {
            cleaned.push('…');
        }
        if cleaned.is_empty() {
            "(see inbox)".to_owned()
        } else {
            cleaned
        }
    }

    fn child_report_wake_notice(
        delivered_to: &CallerRef,
        run_id: OperationId,
        kind: InboxKind,
        summary: &str,
    ) -> String {
        match (delivered_to.session_id.is_none(), kind) {
            (true, InboxKind::NoReport) => format!(
                "A delegated child stopped without reporting (run {run_id}). Read agent_inbox, inspect the session status, acknowledge with agent_inbox_ack, and decide whether to retry or report to the user."
            ),
            (true, InboxKind::Completed | InboxKind::Failed) => {
                let preview = Self::sanitize_wake_summary(summary);
                format!(
                    "A child report is ready (run {run_id}). Read agent_inbox, verify and integrate the result, acknowledge with agent_inbox_ack, and report to the user. Summary: {preview}"
                )
            }
            (false, InboxKind::NoReport) => format!(
                "A delegated child stopped without reporting (run {run_id}). Read your session inbox, inspect the child session, and decide whether to retry or report to your caller."
            ),
            (false, InboxKind::Completed | InboxKind::Failed) => {
                let preview = Self::sanitize_wake_summary(summary);
                format!(
                    "A child report is ready (run {run_id}). Read your session inbox, verify the result, aggregate all required children, then report only to your caller. Summary: {preview}"
                )
            }
        }
    }

    fn wake_caller_for_report(
        &mut self,
        delivered_to: &CallerRef,
        worker: &WorkerRef,
        run_id: OperationId,
        kind: InboxKind,
        summary: &str,
    ) {
        if delivered_to.agent_id == worker.agent_id {
            return;
        }
        if let Some(workspace) = self
            .dispatch
            .workspace_for_agent(delivered_to.agent_id)
            .ok()
            .flatten()
        {
            if let Some((caller_runtime_id, is_resume)) =
                self.live_caller_runtime(workspace, delivered_to.session_id, delivered_to.agent_id)
                && !self.runtime_ready_for_wake(caller_runtime_id, is_resume)
            {
                // Caller is live but mid-turn (`Running`/`Waiting`) or still
                // booting after exact resume. Keep the report durable in inbox
                // and deliver immediately when it transitions to `Ready`/`Ended`.
                return;
            }
            let notice = Self::child_report_wake_notice(delivered_to, run_id, kind, summary);
            if let Ok(caller_run) = self.prompt_agent(
                workspace,
                delivered_to.session_id,
                delivered_to.agent_id,
                &notice,
            ) {
                self.inbox_wake_notified
                    .insert(run_id, (caller_run, Instant::now()));
                return;
            }
            // Only a cross-session Manager keeps the session-level live fallback
            // (when the Manager relaunched under another model) and the next-launch
            // queue fallback. Root Directors (session_id == None) and same-session
            // peers must never wake another Agent or write into a shared slot;
            // their inbox stays durable and `notify_unread_inbox_reports` wakes the
            // exact Agent once resumed.
            if delivered_to.session_id.is_some()
                && worker.session_id != delivered_to.session_id
                && self
                    .prompt(
                        workspace,
                        delivered_to.session_id,
                        &notice,
                        PromptMode::Live,
                    )
                    .is_err()
            {
                let _ =
                    self.queue_prompt_for_next_launch(workspace, delivered_to.session_id, &notice);
            }
        }
    }

    fn unread_inbox_for_caller(
        &self,
        credential: &str,
    ) -> anyhow::Result<Option<CallerUnreadInbox>> {
        let Some(context) = self.try_mcp_dispatch_context(credential)? else {
            return Ok(None);
        };
        let unread = self
            .dispatch
            .inbox(&context.caller)?
            .into_iter()
            .filter(|message| !message.read && message.from.agent_id != context.caller.agent_id)
            .collect();
        Ok(Some(CallerUnreadInbox { context, unread }))
    }

    /// Delivers unread child-report reminders to exact live Agents (including
    /// Directors and Managers resumed after a child completed while stopped)
    /// once they reach `Ready` or `Ended`, without resetting idle-sleep timers,
    /// interrupting busy/unready Agents, or cross-talking across Directors.
    pub fn notify_unread_inbox_reports(&mut self, now: Instant) {
        self.notify_unread_inbox_reports_for(None, now);
    }

    fn notify_unread_inbox_reports_for(
        &mut self,
        only_runtime: Option<AgentRuntimeId>,
        now: Instant,
    ) {
        const RETRY_AFTER: Duration = Duration::from_secs(300);

        let mut unread_runs = std::collections::BTreeSet::new();
        let mut had_read_error = false;
        let mut deliveries = Vec::new();
        for (credential, caller) in &self.mcp_callers {
            let runtime_id = caller.runtime.agent_runtime_id;
            if only_runtime.is_some_and(|target| target != runtime_id) {
                continue;
            }
            let loaded = match self.unread_inbox_for_caller(credential) {
                Ok(Some(loaded)) => loaded,
                Ok(None) => continue,
                Err(_) => {
                    had_read_error = true;
                    continue;
                }
            };
            let CallerUnreadInbox { context, unread } = loaded;
            for message in &unread {
                unread_runs.insert(message.run_id);
            }
            if !self.runtime_ready_for_wake(runtime_id, true) {
                continue;
            }
            let pending: Vec<&InboxMessage> = unread
                .iter()
                .filter(|message| {
                    self.inbox_wake_notified.get(&message.run_id).is_none_or(
                        |(notified_run, last)| {
                            *notified_run != context.run_id
                                || now.saturating_duration_since(*last) >= RETRY_AFTER
                        },
                    )
                })
                .collect();
            let Some(latest) = pending.last() else {
                continue;
            };
            let notice = Self::child_report_wake_notice(
                &context.caller,
                latest.run_id,
                latest.kind,
                &latest.summary,
            );
            let run_ids: Vec<OperationId> = pending.iter().map(|message| message.run_id).collect();
            deliveries.push((context.run_id, run_ids, notice));
        }
        if only_runtime.is_none() && !had_read_error {
            self.inbox_wake_notified
                .retain(|run_id, _| unread_runs.contains(run_id));
        }
        for (caller_run, run_ids, notice) in deliveries {
            if self
                .prompt_run_without_activity(caller_run, &notice)
                .is_ok()
            {
                for run_id in run_ids {
                    self.inbox_wake_notified.insert(run_id, (caller_run, now));
                }
            }
        }
    }
}

struct CallerUnreadInbox {
    context: super::AuthenticatedDispatchCaller,
    unread: Vec<InboxMessage>,
}
