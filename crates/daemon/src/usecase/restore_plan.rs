//! Pure workspace restore plan builder combining interrupted Agent and generic
//! terminal lineages into one deterministic, read-only projection.

use std::collections::{BTreeMap, BTreeSet};

use usagi_core::domain::agent::{
    AgentInventory, AgentRuntimeInventoryState, ProviderKind, ProviderResumeReason,
};
use usagi_core::domain::id::{SessionId, TerminalRef, WorkspaceId};
use usagi_core::domain::restore_plan::{
    RestoreContinuationRef, RestoreItemKind, RestorePlanItem, RestoreResumeTarget,
    WorkspaceRestorePlan,
};
use usagi_core::domain::terminal_launch::{ScreenCheckpointRef, TerminalResumeTarget};

/// Snapshot of one interrupted generic terminal eligible to appear in a
/// workspace restore plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GenericTerminalRestoreEntry {
    pub workspace_id: WorkspaceId,
    pub session_id: Option<SessionId>,
    pub source_terminal: TerminalRef,
    pub continuation: usagi_core::domain::id::TerminalContinuationRef,
    pub profile_id: usagi_core::domain::terminal_launch::TerminalProfileId,
    pub target: Option<TerminalResumeTarget>,
    pub resumable: bool,
    pub reason: Option<String>,
    pub screen_checkpoint: Option<ScreenCheckpointRef>,
}

fn provider_label(provider: Option<ProviderKind>) -> String {
    match provider {
        Some(ProviderKind::Claude) => "claude".to_owned(),
        Some(ProviderKind::Codex) => "codex".to_owned(),
        Some(ProviderKind::Agy) => "agy".to_owned(),
        None => "agent".to_owned(),
    }
}

fn agent_reason_text(reason: ProviderResumeReason) -> &'static str {
    match reason {
        ProviderResumeReason::ExplicitResumeAvailable => "interrupted; ready to resume",
        ProviderResumeReason::LiveOrOwnershipUnknown => {
            "conversation already has a live or unverified runtime"
        }
        ProviderResumeReason::ProviderMetadataUnavailable => {
            "provider conversation id was not captured"
        }
        ProviderResumeReason::AmbiguousProviderMetadata => "provider resume metadata is ambiguous",
        ProviderResumeReason::IncompatibleProviderMetadata => {
            "agent integration or provider metadata is incompatible"
        }
        ProviderResumeReason::SourceAlreadySuperseded => "conversation was already resumed",
    }
}

/// Build the deterministic, read-only restore plan for `workspace_id`.
///
/// Only interrupted / sleeping lineages without an active (`Live` / `Reserved`)
/// runtime appear in the plan. Items whose owning managed session is no longer
/// available are kept visible with `resumable: false` and an explicit reason so
/// callers can inspect their last screen without guessing or spawning.
#[must_use]
pub fn build_workspace_restore_plan(
    workspace_id: WorkspaceId,
    agent_inventory: &AgentInventory,
    agent_checkpoints: &BTreeMap<TerminalRef, ScreenCheckpointRef>,
    generic_entries: &[GenericTerminalRestoreEntry],
    available_sessions: &BTreeSet<SessionId>,
) -> WorkspaceRestorePlan {
    let mut items = collect_agent_restore_items(
        workspace_id,
        agent_inventory,
        agent_checkpoints,
        available_sessions,
    );
    items.extend(collect_generic_terminal_restore_items(
        workspace_id,
        generic_entries,
        available_sessions,
    ));

    items.sort_by(|a, b| {
        a.session_id
            .cmp(&b.session_id)
            .then_with(|| a.kind.cmp(&b.kind))
            .then_with(|| a.continuation.cmp(&b.continuation))
            .then_with(|| a.source_terminal.cmp(&b.source_terminal))
    });

    WorkspaceRestorePlan {
        workspace_id,
        items,
    }
}

fn collect_agent_restore_items(
    workspace_id: WorkspaceId,
    agent_inventory: &AgentInventory,
    agent_checkpoints: &BTreeMap<TerminalRef, ScreenCheckpointRef>,
    available_sessions: &BTreeSet<SessionId>,
) -> Vec<RestorePlanItem> {
    let active_agent_continuations: BTreeSet<_> = agent_inventory
        .runtimes
        .iter()
        .filter(|runtime| {
            matches!(
                runtime.state,
                AgentRuntimeInventoryState::Live | AgentRuntimeInventoryState::Reserved
            )
        })
        .map(|runtime| runtime.continuation)
        .collect();
    let resumable_by_runtime: BTreeMap<_, _> = agent_inventory
        .resumable
        .iter()
        .map(|item| (item.runtime_id, item))
        .collect();

    let mut latest_agent_by_continuation: BTreeMap<_, _> = BTreeMap::new();
    for runtime in &agent_inventory.runtimes {
        if runtime.runtime.terminal.workspace_id != workspace_id
            || !matches!(
                runtime.state,
                AgentRuntimeInventoryState::Interrupted | AgentRuntimeInventoryState::Sleeping
            )
            || active_agent_continuations.contains(&runtime.continuation)
            || resumable_by_runtime
                .get(&runtime.runtime.agent_runtime_id)
                .is_some_and(|item| item.reason == ProviderResumeReason::SourceAlreadySuperseded)
        {
            continue;
        }
        latest_agent_by_continuation.insert(runtime.continuation, runtime);
    }

    latest_agent_by_continuation
        .into_iter()
        .map(|(continuation, runtime)| {
            let resumable_item = resumable_by_runtime.get(&runtime.runtime.agent_runtime_id);
            let session_ok = runtime
                .runtime
                .session_id
                .is_none_or(|session_id| available_sessions.contains(&session_id));
            let (resumable, reason, target, label) = match resumable_item {
                Some(item) if !session_ok => (
                    false,
                    Some("session is no longer available".to_owned()),
                    None,
                    provider_label(item.provider),
                ),
                Some(item) if item.available && item.target.is_some() => (
                    true,
                    Some(if runtime.state == AgentRuntimeInventoryState::Sleeping {
                        "sleeping; ready to resume".to_owned()
                    } else {
                        agent_reason_text(item.reason).to_owned()
                    }),
                    item.target.clone().map(RestoreResumeTarget::Agent),
                    provider_label(item.provider),
                ),
                Some(item) => (
                    false,
                    Some(agent_reason_text(item.reason).to_owned()),
                    None,
                    provider_label(item.provider),
                ),
                None => (
                    false,
                    Some(if session_ok {
                        "provider resume metadata is unavailable".to_owned()
                    } else {
                        "session is no longer available".to_owned()
                    }),
                    None,
                    "agent".to_owned(),
                ),
            };
            RestorePlanItem {
                kind: RestoreItemKind::Agent,
                workspace_id,
                session_id: runtime.runtime.session_id,
                continuation: RestoreContinuationRef::Agent(continuation),
                source_terminal: runtime.runtime.terminal.clone(),
                label,
                resumable,
                reason,
                target,
                screen_checkpoint: agent_checkpoints.get(&runtime.runtime.terminal).cloned(),
            }
        })
        .collect()
}

fn collect_generic_terminal_restore_items(
    workspace_id: WorkspaceId,
    generic_entries: &[GenericTerminalRestoreEntry],
    available_sessions: &BTreeSet<SessionId>,
) -> Vec<RestorePlanItem> {
    let mut items = Vec::new();
    for entry in generic_entries {
        if entry.workspace_id != workspace_id {
            continue;
        }
        let session_ok = entry
            .session_id
            .is_none_or(|session_id| available_sessions.contains(&session_id));
        let (resumable, reason, target) = if !session_ok {
            (
                false,
                Some("session is no longer available".to_owned()),
                None,
            )
        } else if entry.resumable && entry.target.is_some() {
            (
                true,
                entry
                    .reason
                    .clone()
                    .or_else(|| Some("interrupted; ready to resume".to_owned())),
                entry.target.clone().map(RestoreResumeTarget::Terminal),
            )
        } else {
            (
                false,
                entry
                    .reason
                    .clone()
                    .or_else(|| Some("terminal cannot be resumed".to_owned())),
                None,
            )
        };
        items.push(RestorePlanItem {
            kind: RestoreItemKind::Terminal,
            workspace_id,
            session_id: entry.session_id,
            continuation: RestoreContinuationRef::Terminal(entry.continuation),
            source_terminal: entry.source_terminal.clone(),
            label: entry.profile_id.as_str().to_owned(),
            resumable,
            reason,
            target,
            screen_checkpoint: entry.screen_checkpoint.clone(),
        });
    }
    items
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use chrono::{TimeZone, Utc};
    use usagi_core::domain::agent::{
        AgentInventory, AgentResumableInventoryItem, AgentResumeTarget, AgentRuntimeInventoryItem,
        AgentRuntimeInventoryState, ProviderKind, ProviderResumeReason,
    };
    use usagi_core::domain::id::{
        AgentContinuationRef, AgentResumeSourceId, AgentRuntimeId, AgentRuntimeRef,
        DaemonGeneration, SessionId, TerminalContinuationRef, TerminalId, TerminalRef,
        TerminalResumeSourceId, WorkspaceId, WorktreeId,
    };
    use usagi_core::domain::restore_plan::{
        RestoreContinuationRef, RestoreItemKind, RestoreResumeTarget,
    };
    use usagi_core::domain::terminal_launch::{
        ScreenCheckpointRef, TerminalProfileId, TerminalResumeTarget,
    };

    use super::{GenericTerminalRestoreEntry, build_workspace_restore_plan};

    fn term(ws: WorkspaceId, session: Option<SessionId>, wt: WorktreeId) -> TerminalRef {
        TerminalRef {
            daemon_generation: DaemonGeneration::new(),
            terminal_id: TerminalId::new(),
            workspace_id: ws,
            session_id: session,
            worktree_id: wt,
        }
    }

    // Single matrix verifies filtering, deduplication, session gating, reason strings, and deterministic tie-breaking across Agent and generic terminal inputs.
    #[allow(clippy::too_many_lines)]
    #[test]
    fn builds_deterministic_plan_for_agents_and_generic_terminals() {
        let ws = WorkspaceId::new();
        let other_ws = WorkspaceId::new();
        let session_ok = SessionId::new();
        let session_gone = SessionId::new();
        let wt = WorktreeId::new();
        let ts = Utc.with_ymd_and_hms(2026, 8, 19, 12, 0, 0).unwrap();
        let cp = ScreenCheckpointRef::new("b".repeat(64), 4, ts).unwrap();

        let live_cont = AgentContinuationRef::new();
        let interrupted_cont = AgentContinuationRef::new();
        let sleeping_cont = AgentContinuationRef::new();
        let missing_meta_cont = AgentContinuationRef::new();
        let gone_session_cont = AgentContinuationRef::new();
        let superseded_cont = AgentContinuationRef::new();
        let no_resumable_entry_cont = AgentContinuationRef::new();
        let no_resumable_gone_cont = AgentContinuationRef::new();

        let mk_rt = |cont, session, state, w| {
            let t = term(w, session, wt);
            AgentRuntimeInventoryItem {
                integration: None,
                reported_phase: None,
                runtime: AgentRuntimeRef::new(AgentRuntimeId::new(), t, session).unwrap(),
                operation_id: None,
                agent_id: None,
                continuation: cont,
                state,
                resumed_from: None,
                launch_provenance: None,
            }
        };

        let rt_live = mk_rt(
            live_cont,
            Some(session_ok),
            AgentRuntimeInventoryState::Live,
            ws,
        );
        let rt_live_old = mk_rt(
            live_cont,
            Some(session_ok),
            AgentRuntimeInventoryState::Interrupted,
            ws,
        );
        let rt_interrupted = mk_rt(
            interrupted_cont,
            Some(session_ok),
            AgentRuntimeInventoryState::Interrupted,
            ws,
        );
        let rt_sleeping = mk_rt(
            sleeping_cont,
            None,
            AgentRuntimeInventoryState::Sleeping,
            ws,
        );
        let rt_missing_meta = mk_rt(
            missing_meta_cont,
            Some(session_ok),
            AgentRuntimeInventoryState::Interrupted,
            ws,
        );
        let rt_gone = mk_rt(
            gone_session_cont,
            Some(session_gone),
            AgentRuntimeInventoryState::Interrupted,
            ws,
        );
        let rt_superseded = mk_rt(
            superseded_cont,
            Some(session_ok),
            AgentRuntimeInventoryState::Interrupted,
            ws,
        );
        let rt_no_entry = mk_rt(
            no_resumable_entry_cont,
            Some(session_ok),
            AgentRuntimeInventoryState::Interrupted,
            ws,
        );
        let rt_no_entry_gone = mk_rt(
            no_resumable_gone_cont,
            Some(session_gone),
            AgentRuntimeInventoryState::Interrupted,
            ws,
        );
        let rt_other_ws = mk_rt(
            AgentContinuationRef::new(),
            None,
            AgentRuntimeInventoryState::Interrupted,
            other_ws,
        );

        let mk_target = |rt: &AgentRuntimeInventoryItem| AgentResumeTarget {
            continuation: rt.continuation,
            source: AgentResumeSourceId::new(),
            workspace_id: rt.runtime.terminal.workspace_id,
            session_id: rt.runtime.session_id,
            worktree_id: rt.runtime.terminal.worktree_id,
            runtime_id: rt.runtime.agent_runtime_id,
            adapter_revision: 1,
        };

        let inventory = AgentInventory {
            workspace_id: ws,
            runtimes: vec![
                rt_live,
                rt_live_old,
                rt_interrupted.clone(),
                rt_sleeping.clone(),
                rt_missing_meta.clone(),
                rt_gone.clone(),
                rt_superseded.clone(),
                rt_no_entry,
                rt_no_entry_gone,
                rt_other_ws,
            ],
            resumable: vec![
                AgentResumableInventoryItem {
                    runtime_id: rt_interrupted.runtime.agent_runtime_id,
                    target: Some(mk_target(&rt_interrupted)),
                    available: true,
                    reason: ProviderResumeReason::ExplicitResumeAvailable,
                    provider: Some(ProviderKind::Claude),
                    last_known_phase: None,
                },
                AgentResumableInventoryItem {
                    runtime_id: rt_sleeping.runtime.agent_runtime_id,
                    target: Some(mk_target(&rt_sleeping)),
                    available: true,
                    reason: ProviderResumeReason::ExplicitResumeAvailable,
                    provider: Some(ProviderKind::Codex),
                    last_known_phase: None,
                },
                AgentResumableInventoryItem {
                    runtime_id: rt_missing_meta.runtime.agent_runtime_id,
                    target: None,
                    available: false,
                    reason: ProviderResumeReason::ProviderMetadataUnavailable,
                    provider: Some(ProviderKind::Agy),
                    last_known_phase: None,
                },
                AgentResumableInventoryItem {
                    runtime_id: rt_gone.runtime.agent_runtime_id,
                    target: Some(mk_target(&rt_gone)),
                    available: true,
                    reason: ProviderResumeReason::ExplicitResumeAvailable,
                    provider: None,
                    last_known_phase: None,
                },
                AgentResumableInventoryItem {
                    runtime_id: rt_superseded.runtime.agent_runtime_id,
                    target: None,
                    available: false,
                    reason: ProviderResumeReason::SourceAlreadySuperseded,
                    provider: Some(ProviderKind::Claude),
                    last_known_phase: None,
                },
            ],
        };

        let mut agent_checkpoints = BTreeMap::new();
        agent_checkpoints.insert(rt_interrupted.runtime.terminal.clone(), cp.clone());

        let gen_ok_term = term(ws, Some(session_ok), wt);
        let gen_ok_cont = TerminalContinuationRef::new();
        let gen_target = TerminalResumeTarget {
            workspace_id: ws,
            session_id: Some(session_ok),
            worktree_id: wt,
            profile_id: TerminalProfileId::new("login-shell").unwrap(),
            profile_revision: 1,
            continuation: gen_ok_cont,
            source_id: TerminalResumeSourceId::new(),
            source_terminal: gen_ok_term.clone(),
        };
        let generic_entries = vec![
            GenericTerminalRestoreEntry {
                workspace_id: ws,
                session_id: Some(session_ok),
                source_terminal: gen_ok_term,
                continuation: gen_ok_cont,
                profile_id: TerminalProfileId::new("login-shell").unwrap(),
                target: Some(gen_target),
                resumable: true,
                reason: None,
                screen_checkpoint: Some(cp.clone()),
            },
            GenericTerminalRestoreEntry {
                workspace_id: ws,
                session_id: Some(session_gone),
                source_terminal: term(ws, Some(session_gone), wt),
                continuation: TerminalContinuationRef::new(),
                profile_id: TerminalProfileId::new("login-shell").unwrap(),
                target: None,
                resumable: true,
                reason: None,
                screen_checkpoint: None,
            },
            GenericTerminalRestoreEntry {
                workspace_id: ws,
                session_id: None,
                source_terminal: term(ws, None, wt),
                continuation: TerminalContinuationRef::new(),
                profile_id: TerminalProfileId::new("login-shell").unwrap(),
                target: None,
                resumable: false,
                reason: None,
                screen_checkpoint: None,
            },
            GenericTerminalRestoreEntry {
                workspace_id: other_ws,
                session_id: None,
                source_terminal: term(other_ws, None, wt),
                continuation: TerminalContinuationRef::new(),
                profile_id: TerminalProfileId::new("login-shell").unwrap(),
                target: None,
                resumable: false,
                reason: None,
                screen_checkpoint: None,
            },
        ];

        let plan = build_workspace_restore_plan(
            ws,
            &inventory,
            &agent_checkpoints,
            &generic_entries,
            &BTreeSet::from([session_ok]),
        );

        assert_eq!(plan.workspace_id, ws);
        // Live and superseded continuations + foreign workspace are excluded.
        assert_eq!(plan.items.len(), 9);
        assert!(plan.items.iter().any(|item| {
            item.kind == RestoreItemKind::Agent
                && item.resumable
                && item.label == "claude"
                && item.screen_checkpoint.as_ref() == Some(&cp)
                && matches!(item.target, Some(RestoreResumeTarget::Agent(_)))
        }));
        assert!(plan.items.iter().any(|item| {
            item.kind == RestoreItemKind::Agent
                && item.resumable
                && item.label == "codex"
                && item.reason.as_deref() == Some("sleeping; ready to resume")
        }));
        assert!(plan.items.iter().any(|item| {
            item.kind == RestoreItemKind::Terminal
                && item.resumable
                && item.label == "login-shell"
                && item.screen_checkpoint.as_ref() == Some(&cp)
                && matches!(item.target, Some(RestoreResumeTarget::Terminal(_)))
        }));
        assert!(plan.items.iter().any(|item| {
            item.kind == RestoreItemKind::Terminal
                && !item.resumable
                && item.reason.as_deref() == Some("session is no longer available")
        }));
        assert!(plan.items.iter().any(|item| {
            item.kind == RestoreItemKind::Agent
                && item.continuation == super::RestoreContinuationRef::Agent(gone_session_cont)
                && !item.resumable
                && item.target.is_none()
                && item.reason.as_deref() == Some("session is no longer available")
        }));
        assert!(plan.items.iter().any(|item| {
            item.kind == RestoreItemKind::Agent
                && item.continuation == super::RestoreContinuationRef::Agent(missing_meta_cont)
                && !item.resumable
                && item.target.is_none()
                && item.label == "agy"
                && item.reason.as_deref() == Some("provider conversation id was not captured")
        }));
        assert!(plan.items.iter().any(|item| {
            item.kind == RestoreItemKind::Terminal
                && !item.resumable
                && item.reason.as_deref() == Some("terminal cannot be resumed")
        }));

        // Exercise remaining agent reason text strings with exact expected text.
        for (reason, expected) in [
            (
                ProviderResumeReason::ExplicitResumeAvailable,
                "interrupted; ready to resume",
            ),
            (
                ProviderResumeReason::LiveOrOwnershipUnknown,
                "conversation already has a live or unverified runtime",
            ),
            (
                ProviderResumeReason::ProviderMetadataUnavailable,
                "provider conversation id was not captured",
            ),
            (
                ProviderResumeReason::AmbiguousProviderMetadata,
                "provider resume metadata is ambiguous",
            ),
            (
                ProviderResumeReason::IncompatibleProviderMetadata,
                "agent integration or provider metadata is incompatible",
            ),
            (
                ProviderResumeReason::SourceAlreadySuperseded,
                "conversation was already resumed",
            ),
        ] {
            assert_eq!(super::agent_reason_text(reason), expected);
        }

        // Tie-break deterministic ordering by source_terminal when two entries
        // share the same scope, kind, and continuation.
        let shared_cont = TerminalContinuationRef::new();
        let term_a = term(ws, None, wt);
        let term_b = term(ws, None, wt);
        let tied = build_workspace_restore_plan(
            ws,
            &AgentInventory {
                workspace_id: ws,
                runtimes: Vec::new(),
                resumable: Vec::new(),
            },
            &BTreeMap::new(),
            &[
                GenericTerminalRestoreEntry {
                    workspace_id: ws,
                    session_id: None,
                    source_terminal: term_a.clone(),
                    continuation: shared_cont,
                    profile_id: TerminalProfileId::new("login-shell").unwrap(),
                    target: None,
                    resumable: false,
                    reason: None,
                    screen_checkpoint: None,
                },
                GenericTerminalRestoreEntry {
                    workspace_id: ws,
                    session_id: None,
                    source_terminal: term_b.clone(),
                    continuation: shared_cont,
                    profile_id: TerminalProfileId::new("login-shell").unwrap(),
                    target: None,
                    resumable: false,
                    reason: None,
                    screen_checkpoint: None,
                },
            ],
            &BTreeSet::new(),
        );
        assert_eq!(tied.items.len(), 2);
        assert!(tied.items[0].source_terminal <= tied.items[1].source_terminal);
    }

    #[test]
    fn restore_items_require_both_resumable_flag_and_target() {
        let ws = WorkspaceId::new();
        let wt = WorktreeId::new();
        let cont_no_target = AgentContinuationRef::new();
        let cont_unavailable = AgentContinuationRef::new();
        let mk_rt = |cont| AgentRuntimeInventoryItem {
            integration: None,
            reported_phase: None,
            runtime: AgentRuntimeRef::new(AgentRuntimeId::new(), term(ws, None, wt), None).unwrap(),
            operation_id: None,
            agent_id: None,
            continuation: cont,
            state: AgentRuntimeInventoryState::Interrupted,
            resumed_from: None,
            launch_provenance: None,
        };
        let rt_no_target = mk_rt(cont_no_target);
        let rt_unavailable = mk_rt(cont_unavailable);
        let unavail_target = AgentResumeTarget {
            continuation: cont_unavailable,
            source: AgentResumeSourceId::new(),
            workspace_id: ws,
            session_id: None,
            worktree_id: wt,
            runtime_id: rt_unavailable.runtime.agent_runtime_id,
            adapter_revision: 1,
        };
        let inventory = AgentInventory {
            workspace_id: ws,
            runtimes: vec![rt_no_target.clone(), rt_unavailable.clone()],
            resumable: vec![
                AgentResumableInventoryItem {
                    runtime_id: rt_no_target.runtime.agent_runtime_id,
                    target: None,
                    available: true,
                    reason: ProviderResumeReason::ProviderMetadataUnavailable,
                    provider: Some(ProviderKind::Claude),
                    last_known_phase: None,
                },
                AgentResumableInventoryItem {
                    runtime_id: rt_unavailable.runtime.agent_runtime_id,
                    target: Some(unavail_target),
                    available: false,
                    reason: ProviderResumeReason::LiveOrOwnershipUnknown,
                    provider: Some(ProviderKind::Codex),
                    last_known_phase: None,
                },
            ],
        };
        let term_no_target = term(ws, None, wt);
        let term_unavail = term(ws, None, wt);
        let term_unavail_cont = TerminalContinuationRef::new();
        let term_target = TerminalResumeTarget {
            workspace_id: ws,
            session_id: None,
            worktree_id: wt,
            profile_id: TerminalProfileId::new("login-shell").unwrap(),
            profile_revision: 1,
            continuation: term_unavail_cont,
            source_id: TerminalResumeSourceId::new(),
            source_terminal: term_unavail.clone(),
        };
        let generic_entries = vec![
            GenericTerminalRestoreEntry {
                workspace_id: ws,
                session_id: None,
                source_terminal: term_no_target,
                continuation: TerminalContinuationRef::new(),
                profile_id: TerminalProfileId::new("login-shell").unwrap(),
                target: None,
                resumable: true,
                reason: None,
                screen_checkpoint: None,
            },
            GenericTerminalRestoreEntry {
                workspace_id: ws,
                session_id: None,
                source_terminal: term_unavail,
                continuation: term_unavail_cont,
                profile_id: TerminalProfileId::new("login-shell").unwrap(),
                target: Some(term_target),
                resumable: false,
                reason: None,
                screen_checkpoint: None,
            },
        ];
        let plan = build_workspace_restore_plan(
            ws,
            &inventory,
            &BTreeMap::new(),
            &generic_entries,
            &BTreeSet::new(),
        );
        assert_eq!(plan.items.len(), 4);
        for item in &plan.items {
            assert!(!item.resumable);
            assert!(item.target.is_none());
        }
    }

    #[test]
    fn restore_plan_excludes_reserved_and_distinguishes_sleeping_from_interrupted() {
        let ws = WorkspaceId::new();
        let wt = WorktreeId::new();
        let session = SessionId::new();
        let available_sessions = BTreeSet::from([session]);

        let reserved_cont = AgentContinuationRef::new();
        let sleeping_cont = AgentContinuationRef::new();
        let interrupted_cont = AgentContinuationRef::new();

        let mk_rt = |cont, state| AgentRuntimeInventoryItem {
            integration: None,
            reported_phase: None,
            runtime: AgentRuntimeRef::new(
                AgentRuntimeId::new(),
                term(ws, Some(session), wt),
                Some(session),
            )
            .unwrap(),
            operation_id: None,
            agent_id: None,
            continuation: cont,
            state,
            resumed_from: None,
            launch_provenance: None,
        };
        let rt_reserved_old = mk_rt(reserved_cont, AgentRuntimeInventoryState::Interrupted);
        let rt_reserved_active = mk_rt(reserved_cont, AgentRuntimeInventoryState::Reserved);
        let rt_sleeping = mk_rt(sleeping_cont, AgentRuntimeInventoryState::Sleeping);
        let rt_interrupted = mk_rt(interrupted_cont, AgentRuntimeInventoryState::Interrupted);

        let mk_resumable = |rt: &AgentRuntimeInventoryItem| AgentResumableInventoryItem {
            runtime_id: rt.runtime.agent_runtime_id,
            target: Some(AgentResumeTarget {
                continuation: rt.continuation,
                source: AgentResumeSourceId::new(),
                workspace_id: ws,
                session_id: rt.runtime.session_id,
                worktree_id: wt,
                runtime_id: rt.runtime.agent_runtime_id,
                adapter_revision: 1,
            }),
            available: true,
            reason: ProviderResumeReason::ExplicitResumeAvailable,
            provider: Some(ProviderKind::Claude),
            last_known_phase: None,
        };
        let inventory = AgentInventory {
            workspace_id: ws,
            runtimes: vec![
                rt_reserved_old,
                rt_reserved_active,
                rt_sleeping.clone(),
                rt_interrupted.clone(),
            ],
            resumable: vec![mk_resumable(&rt_sleeping), mk_resumable(&rt_interrupted)],
        };

        let plan = build_workspace_restore_plan(
            ws,
            &inventory,
            &BTreeMap::new(),
            &[],
            &available_sessions,
        );

        // Reserved continuation is excluded even though it had an older Interrupted record.
        assert!(
            !plan
                .items
                .iter()
                .any(|item| item.continuation == RestoreContinuationRef::Agent(reserved_cont))
        );

        let sleeping_item = plan
            .items
            .iter()
            .find(|item| item.continuation == RestoreContinuationRef::Agent(sleeping_cont))
            .expect("sleeping item");
        assert!(sleeping_item.resumable);
        assert_eq!(
            sleeping_item.reason.as_deref(),
            Some("sleeping; ready to resume")
        );

        let interrupted_item = plan
            .items
            .iter()
            .find(|item| item.continuation == RestoreContinuationRef::Agent(interrupted_cont))
            .expect("interrupted item");
        assert!(interrupted_item.resumable);
        assert_eq!(
            interrupted_item.reason.as_deref(),
            Some("interrupted; ready to resume")
        );
    }

    #[test]
    fn restore_plan_distinguishes_missing_metadata_reasons_and_sorts_deterministically() {
        let ws = WorkspaceId::new();
        let wt = WorktreeId::new();
        let mut sessions = [SessionId::new(), SessionId::new()];
        sessions.sort();
        let (session_a, session_b) = (sessions[0], sessions[1]);
        let missing_session = SessionId::new();
        let available_sessions = BTreeSet::from([session_a, session_b]);

        let mut same_session_conts = [AgentContinuationRef::new(), AgentContinuationRef::new()];
        same_session_conts.sort();
        let (no_meta_ok_cont, session_a_later_cont) =
            (same_session_conts[0], same_session_conts[1]);
        let no_meta_missing_cont = AgentContinuationRef::new();
        let mk_rt = |session, cont| AgentRuntimeInventoryItem {
            integration: None,
            reported_phase: None,
            runtime: AgentRuntimeRef::new(AgentRuntimeId::new(), term(ws, session, wt), session)
                .unwrap(),
            operation_id: None,
            agent_id: None,
            continuation: cont,
            state: AgentRuntimeInventoryState::Interrupted,
            resumed_from: None,
            launch_provenance: None,
        };
        let inventory = AgentInventory {
            workspace_id: ws,
            runtimes: vec![
                mk_rt(Some(session_b), AgentContinuationRef::new()),
                mk_rt(Some(session_a), session_a_later_cont),
                mk_rt(Some(session_a), no_meta_ok_cont),
                mk_rt(Some(missing_session), no_meta_missing_cont),
            ],
            resumable: Vec::new(),
        };
        let generic_entries = vec![GenericTerminalRestoreEntry {
            workspace_id: ws,
            session_id: Some(session_a),
            source_terminal: term(ws, Some(session_a), wt),
            continuation: TerminalContinuationRef::new(),
            profile_id: TerminalProfileId::new("login-shell").unwrap(),
            target: None,
            resumable: false,
            reason: None,
            screen_checkpoint: None,
        }];

        let plan = build_workspace_restore_plan(
            ws,
            &inventory,
            &BTreeMap::new(),
            &generic_entries,
            &available_sessions,
        );

        let no_meta_ok = plan
            .items
            .iter()
            .find(|item| item.continuation == RestoreContinuationRef::Agent(no_meta_ok_cont))
            .expect("no-meta ok session");
        assert!(!no_meta_ok.resumable);
        assert_eq!(
            no_meta_ok.reason.as_deref(),
            Some("provider resume metadata is unavailable")
        );

        let no_meta_missing = plan
            .items
            .iter()
            .find(|item| item.continuation == RestoreContinuationRef::Agent(no_meta_missing_cont))
            .expect("no-meta missing session");
        assert!(!no_meta_missing.resumable);
        assert_eq!(
            no_meta_missing.reason.as_deref(),
            Some("session is no longer available")
        );

        for pair in plan.items.windows(2) {
            let left = (
                pair[0].session_id,
                pair[0].kind,
                &pair[0].continuation,
                &pair[0].source_terminal,
            );
            let right = (
                pair[1].session_id,
                pair[1].kind,
                &pair[1].continuation,
                &pair[1].source_terminal,
            );
            assert!(
                left <= right,
                "items out of canonical order: {left:?} > {right:?}"
            );
        }
    }
}
