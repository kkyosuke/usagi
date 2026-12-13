//! Conversation-scoped decision authority, independent of retained run history.

use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};
use usagi_core::domain::id::{OperationId, UserDecisionId};

use super::{
    AgentRuntime, BTreeSet, DispatchBinding, ErrorCode, ProtocolError, RunStatus,
    UserDecisionOwner, dispatch_binding_unavailable, map_dispatch_storage_error,
    unknown_caller_provenance,
};
use crate::usecase::runtime::DurableRuntimeRecord;

pub(super) struct ConversationDecisionAuthority {
    pub owner: UserDecisionOwner,
    pub aliases: Vec<UserDecisionOwner>,
}

impl ConversationDecisionAuthority {
    fn new(owner: UserDecisionOwner, mut aliases: Vec<UserDecisionOwner>) -> Self {
        aliases.retain(|alias| alias != &owner);
        Self { owner, aliases }
    }

    fn into_owners(mut self) -> Vec<UserDecisionOwner> {
        self.aliases.push(self.owner);
        self.aliases
    }
}

impl AgentRuntime {
    /// Resolves decision authority only after authenticating the current live
    /// runtime and dispatch run. Exact resume retains the conversation's immutable
    /// owner; the credential and report/completion fence still name the new run.
    ///
    /// # Panics
    /// Panics if an internal authority resolver returns an empty owner set.
    pub fn mcp_user_decision_owner(
        &self,
        credential: &str,
    ) -> Result<UserDecisionOwner, ProtocolError> {
        Ok(self
            .mcp_user_decision_owners(credential)?
            .into_iter()
            .next()
            .expect("resolved conversation authority includes its canonical owner"))
    }

    /// Returns the primary owner followed by any other immutable owners used by
    /// retained legacy incarnations of the same exact conversation. New runs
    /// copy this set; they never acquire an alias merely by reusing an Agent.
    ///
    /// # Panics
    /// Panics if an authenticated dispatch context loses its runtime during
    /// this immutable lookup, which would violate the owner invariant.
    pub fn mcp_user_decision_owners(
        &self,
        credential: &str,
    ) -> Result<Vec<UserDecisionOwner>, ProtocolError> {
        let context = self
            .mcp_dispatch_context(credential)
            .ok_or_else(unknown_caller_provenance)?;
        let record = self
            .coordinator
            .record_for(&context.runtime)
            .expect("authenticated dispatch context verified this runtime");
        let run = self
            .dispatch
            .run(context.run_id)
            .map_err(map_dispatch_storage_error)?
            .filter(|run| {
                run.status == RunStatus::Running && run.agent_id == context.caller.agent_id
            })
            .ok_or_else(unknown_caller_provenance)?;
        if record.operation.operation_id != run.run_id {
            return Err(unknown_caller_provenance());
        }
        let authority = if record.user_decision_owner.is_some() {
            self.user_decision_authority_for_record(record, &[])
        } else {
            self.user_decision_authority_for_record(
                record,
                &self.coordinator.records().collect::<Vec<_>>(),
            )
        }?;
        Ok(authority.into_owners())
    }

    /// Submit one reminder per live conversation for newly available answers.
    /// A PTY write can succeed before the provider consumes it. Retry unread
    /// answers after a grace period, or immediately in a new exact-resume run.
    pub fn notify_decision_answers(
        &mut self,
        unread: &BTreeMap<UserDecisionId, UserDecisionOwner>,
        notified: &mut BTreeMap<UserDecisionId, (OperationId, Instant)>,
        now: Instant,
    ) {
        const RETRY_AFTER: Duration = Duration::from_secs(300);
        const NOTICE: &str = "usagi: 質問への回答が届きました。user_decision_list で未受信の回答を確認し、回答を読み取ってから user_decision_ack で受信確認して作業を続けてください。";

        notified.retain(|id, (_, last)| {
            unread.contains_key(id) && now.duration_since(*last) < RETRY_AFTER
        });
        let mut deliveries = Vec::new();
        for (credential, caller) in &self.mcp_callers {
            let Ok(record) = self.coordinator.record_for(&caller.runtime) else {
                continue;
            };
            if record.state != crate::usecase::runtime::RuntimeState::Running {
                continue;
            }
            let candidates = unread.iter().filter(|(id, owner)| {
                notified
                    .get(id)
                    .is_none_or(|(run, _)| *run != caller.operation)
                    && owner.workspace_id == caller.runtime.terminal.workspace_id
                    && owner.session_id == caller.runtime.session_id
                    && record.user_decision_owner.as_ref().is_none_or(|anchor| {
                        anchor == *owner || record.user_decision_owner_aliases.contains(owner)
                    })
            });
            let mut candidates = candidates.peekable();
            if candidates.peek().is_none() {
                continue;
            }
            let Ok(owners) = self.mcp_user_decision_owners(credential) else {
                continue;
            };
            let ids: Vec<_> = candidates
                .filter(|(_, owner)| owners.contains(owner))
                .map(|(id, _)| *id)
                .collect();
            if !ids.is_empty() {
                deliveries.push((caller.operation, ids));
            }
        }
        for (run, ids) in deliveries {
            if self.prompt_run_without_activity(run, NOTICE).is_ok() {
                notified.extend(ids.into_iter().map(|id| (id, (run, now))));
            }
        }
    }

    /// Legacy records have no anchor. Follow only the retained, fully fenced
    /// exact-resume chain; never infer authority from a reused Agent identity or
    /// its creation audit. If older history was collected, the oldest verifiable
    /// binding is the boundary of the authority we can recover.
    pub(super) fn user_decision_authority_for_record(
        &self,
        record: &DurableRuntimeRecord,
        records: &[&DurableRuntimeRecord],
    ) -> Result<ConversationDecisionAuthority, ProtocolError> {
        let mut cursor = record;
        let mut seen = BTreeSet::new();
        let mut binding = self
            .decision_binding(record)?
            .ok_or_else(dispatch_binding_unavailable)?;
        let initial_worker = binding.worker.clone();
        let mut aliases = Vec::new();
        loop {
            if !seen.insert(cursor.runtime.agent_runtime_id) {
                return Err(decision_lineage_unavailable());
            }
            if binding.worker != initial_worker {
                return Err(decision_lineage_unavailable());
            }
            if let Some(owner) = &cursor.user_decision_owner {
                if owner.workspace_id != record.runtime.terminal.workspace_id
                    || owner.session_id != binding.worker.session_id
                    || owner.caller != binding.caller
                    || (cursor.resumed_from.is_none()
                        && owner.run_id != cursor.operation.operation_id)
                    || cursor.user_decision_owner_aliases.iter().any(|alias| {
                        alias.workspace_id != owner.workspace_id
                            || alias.session_id != owner.session_id
                    })
                {
                    return Err(decision_lineage_unavailable());
                }
                for alias in &cursor.user_decision_owner_aliases {
                    if !aliases.contains(alias) {
                        aliases.push(alias.clone());
                    }
                }
                return Ok(ConversationDecisionAuthority::new(owner.clone(), aliases));
            }
            let fallback = UserDecisionOwner {
                workspace_id: record.runtime.terminal.workspace_id,
                session_id: binding.worker.session_id,
                caller: binding.caller.clone(),
                run_id: cursor.operation.operation_id,
            };
            // Retained runtimes have unique operation IDs, and `seen` rejects
            // revisiting a runtime, so each legacy fallback is distinct.
            aliases.push(fallback.clone());
            let source = cursor.resumed_from.and_then(|source_id| {
                records
                    .iter()
                    .find(|candidate| candidate.resume_source == Some(source_id))
            });
            let Some(source) = source else {
                return Ok(ConversationDecisionAuthority::new(fallback, aliases));
            };
            if cursor.continuation.is_none()
                || source.continuation != cursor.continuation
                || source.superseded_by != Some(cursor.runtime.agent_runtime_id)
                || source.runtime.terminal.workspace_id != cursor.runtime.terminal.workspace_id
                || source.runtime.session_id != cursor.runtime.session_id
                || source.runtime.terminal.worktree_id != cursor.runtime.terminal.worktree_id
                || source.launch.request.scope != cursor.launch.request.scope
            {
                return Err(decision_lineage_unavailable());
            }
            let Some(source_binding) = self.decision_binding(source)? else {
                // Runtime and dispatch histories have independent retention.
                // A missing ancestor binding ends recovery without authorizing
                // a guess or blocking this source's otherwise valid resume.
                return Ok(ConversationDecisionAuthority::new(fallback, aliases));
            };
            binding = source_binding;
            cursor = source;
        }
    }

    /// Resolves a retained runtime record's exact binding, or recovers it from
    /// daemon-stamped `user_decision_owner` + `launch_provenance.agent_id`
    /// anchors if `RUN_RETENTION` already pruned the finished run's binding.
    /// Legacy records lacking either anchor remain fail-closed (`Ok(None)`).
    pub(super) fn source_binding_for_resume(
        &self,
        record: &DurableRuntimeRecord,
    ) -> Result<Option<DispatchBinding>, ProtocolError> {
        if let Some(binding) = self
            .dispatch
            .binding(record.operation.operation_id)
            .map_err(map_dispatch_storage_error)?
        {
            return Ok(Some(binding));
        }
        let (Some(owner), Some(agent_id)) = (
            record.user_decision_owner.as_ref(),
            record
                .launch_provenance
                .as_ref()
                .and_then(|provenance| provenance.agent_id),
        ) else {
            return Ok(None);
        };
        if owner.workspace_id != record.runtime.terminal.workspace_id
            || owner.session_id != record.runtime.session_id
        {
            return Ok(None);
        }
        let Some(agent) = self
            .dispatch
            .agent_in_workspace(owner.workspace_id, agent_id)
            .map_err(map_dispatch_storage_error)?
        else {
            return Ok(None);
        };
        if agent.session_id != record.runtime.session_id {
            return Ok(None);
        }
        Ok(Some(DispatchBinding {
            run_id: record.operation.operation_id,
            caller: owner.caller.clone(),
            worker: super::WorkerRef {
                session_id: record.runtime.session_id,
                agent_id,
            },
        }))
    }

    fn decision_binding(
        &self,
        record: &DurableRuntimeRecord,
    ) -> Result<Option<DispatchBinding>, ProtocolError> {
        let Some(binding) = self.source_binding_for_resume(record)? else {
            return Ok(None);
        };
        if binding.run_id != record.operation.operation_id
            || binding.worker.session_id != record.runtime.session_id
            || self
                .dispatch
                .workspace_for_agent(binding.worker.agent_id)
                .map_err(map_dispatch_storage_error)?
                != Some(record.runtime.terminal.workspace_id)
        {
            return Err(decision_lineage_unavailable());
        }
        Ok(Some(binding))
    }
}

fn decision_lineage_unavailable() -> ProtocolError {
    ProtocolError::new(
        ErrorCode::OwnershipUnknown,
        "conversation decision authority is unavailable",
    )
}
