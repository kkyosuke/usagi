//! Composition adapter for daemon request families and response shaping.
//!
//! Socket acceptance, process lifecycle, and worker ownership stay in the parent
//! module. This boundary binds already-admitted IPC requests to the injected
//! daemon runtimes and stores.

mod github_source;
mod scratchpad;
pub(super) mod session;
mod user_decision_page;

use session::{AgentDispatchRequest, authorize_delegation, dispatch_session_action};
use usagi_core::domain::agent::{AgentLaunchClient, AgentLaunchEntry, AgentLaunchSource};
use usagi_daemon::usecase::agent_ipc::AgentLaunchContext;

/// Metadata from the admitted connection; presentation labels confer no authority.
pub(super) fn launch_context(
    source: AgentLaunchSource,
    entrypoint: AgentLaunchEntry,
    client: Option<&AgentLaunchClient>,
    caller: Option<&usagi_core::domain::agent::CallerRef>,
    caller_operation_id: Option<usagi_core::domain::id::OperationId>,
) -> AgentLaunchContext {
    AgentLaunchContext {
        source,
        entrypoint,
        client: client.cloned(),
        caller: caller.cloned(),
        caller_operation_id,
    }
}

use super::{
    AgentAdmission, AgentReadiness, AgentReadinessPreflight, Arc, BTreeMap, BTreeSet, ConnectionId,
    ConnectionWorkspace, CurrentLocatorFile, DEFAULT_GENERATION_LIMIT, DaemonRequest, Deserialize,
    DispatchStore, DispatchToolAction, Envelope, EnvelopeKind, ErrorCode, ErrorLog,
    GenerationFence, GenerationRegistry, GenerationRegistryFile, INBOX_PAGE_MAX, InboxCursor,
    MetricsObserver, MetricsSample, OperationId, Ordering, Path, PathBuf, PeerProcess,
    PendingDaemonAgentRestart, ReadinessPolicy, ResponseOutcome, SessionId, SessionRuntimeError,
    SessionScopeResolver, SharedAgentRuntime, SharedMetricsBroker, SharedPrInventory,
    SharedProcessResourceSampler, SharedSessionRuntime, SharedTerminalRuntime, SystemGit,
    TeardownSignal, TerminalId, TerminalPipelineMetrics, UnixStandbyProbe, UserDecisionStore,
    WorkspaceId, clear_pending_daemon_agent_restart, current_build, observe_generation_process,
    output_pipeline_counters, paths, perform_compensating_remove, perform_create,
    perform_delegated_create, perform_remove_with_merged_head, pr_projection_counters,
    process_start_identity, readiness_verdict, recover_rollover, restore_pending_daemon_agents,
    rollover_trigger, validate_owned_directory, write_pending_daemon_agent_restart,
};

pub(super) struct DispatchToolContext<'a> {
    pub(super) agent: &'a SharedAgentRuntime,
    pub(super) terminal: &'a SharedTerminalRuntime,
    pub(super) bound: &'a ConnectionWorkspace,
    pub(super) pr_inventory: &'a SharedPrInventory,
    pub(super) decisions: &'a UserDecisionStore,
    pub(super) launch_client: Option<&'a AgentLaunchClient>,
}

#[coverage(off)] // coverage: reason=composition owner=daemon expires=2027-01-31 tests=production_dispatch_worker_complete_reaches_the_caller_inbox
pub(super) fn dispatch_dispatch_tool(
    context: &DispatchToolContext<'_>,
    request_id: usagi_core::infrastructure::ipc::RequestId,
    request: DaemonRequest,
    body: &serde_json::Value,
    hello: &usagi_core::infrastructure::ipc::ServerHello,
) -> usagi_core::infrastructure::ipc::Envelope {
    if matches!(&request, DaemonRequest::DispatchTool { action, .. } if !action.is_user_decision())
    {
        dispatch_agent_tool(context, request_id, request, body, hello)
    } else {
        dispatch_user_decision(
            context.agent,
            context.bound,
            context.decisions,
            request_id,
            request,
            body,
            hello,
        )
    }
}

#[allow(clippy::too_many_lines)] // One handler keeps authentication and durable routing atomic.
#[coverage(off)] // coverage: reason=composition owner=daemon expires=2027-01-31 tests=production_dispatch_worker_complete_reaches_the_caller_inbox
pub(super) fn dispatch_agent_tool(
    context: &DispatchToolContext<'_>,
    request_id: usagi_core::infrastructure::ipc::RequestId,
    request: DaemonRequest,
    body: &serde_json::Value,
    hello: &usagi_core::infrastructure::ipc::ServerHello,
) -> usagi_core::infrastructure::ipc::Envelope {
    use chrono::{DateTime, Utc};
    use usagi_core::domain::agent::{
        AgentProfileId, AgentStatus, InboxKind, ModelSelector, StructuredResult,
    };
    use usagi_core::domain::id::{AgentId, OperationId};
    use usagi_core::infrastructure::ipc::{DispatchAgentIntent, DispatchIntent};
    use usagi_core::infrastructure::ipc::{ErrorCode, ProtocolError, ResponseOutcome};

    #[derive(Deserialize)]
    struct SessionPayload {
        name: String,
        #[serde(default)]
        role: Option<usagi_core::domain::role::RoleId>,
    }
    #[derive(Deserialize)]
    struct DispatchPayload {
        session: SessionPayload,
        agent: serde_json::Value,
        prompt: String,
    }
    #[derive(Deserialize)]
    struct AgentIdPayload {
        agent_id: AgentId,
    }
    #[derive(Deserialize)]
    struct ReportPayload {
        summary: String,
        #[serde(default)]
        result: Option<StructuredResult>,
        #[serde(default)]
        error: Option<String>,
        #[serde(default)]
        run_id: Option<OperationId>,
    }
    #[derive(Deserialize)]
    struct InboxPayload {
        #[serde(default)]
        cursor: Option<u64>,
        #[serde(default)]
        limit: Option<usize>,
        #[serde(default)]
        since: Option<DateTime<Utc>>,
        #[serde(default)]
        unread_only: bool,
    }
    #[derive(Deserialize)]
    struct InboxAckPayload {
        cursor: u64,
    }
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct TerminalReadPayload {
        terminal_id: TerminalId,
        #[serde(default = "default_terminal_read_lines")]
        lines: usize,
    }

    fn default_terminal_read_lines() -> usize {
        usagi_core::usecase::terminal_observation::TERMINAL_READ_DEFAULT_LINES
    }

    let agent = context.agent;
    let terminal = context.terminal;
    let bound = context.bound;
    let pr_inventory = context.pr_inventory;

    let parsed = match request {
        DaemonRequest::DispatchTool {
            action,
            operation_id,
            payload,
            caller_context,
        } => Some((action, operation_id, payload, caller_context)),
        _ => None,
    };
    let Some((action, operation_id, payload, caller_context)) = parsed else {
        return usagi_daemon::presentation::ipc::reject_unhandled_request(
            request_id,
            body.clone(),
            hello,
        );
    };
    let response = (|| -> Result<(ResponseOutcome, serde_json::Value), ProtocolError> {
        let credential = caller_context
            .as_ref()
            .filter(|context| !context.credential.is_empty())
            .ok_or_else(|| {
                ProtocolError::new(
                    ErrorCode::OwnershipUnknown,
                    "agent caller provenance is unknown",
                )
            })?;
        let workspace = bound
            .sessions()
            .lock()
            .map_err(|_| {
                ProtocolError::new(ErrorCode::Unavailable, "session runtime is unavailable")
            })?
            .workspace_id()
            .map_err(|_| {
                ProtocolError::new(
                    ErrorCode::Unavailable,
                    "daemon could not read managed sessions",
                )
            })?;
        let runtime = agent.lock().map_err(|_| {
            ProtocolError::new(ErrorCode::Unavailable, "agent owner is unavailable")
        })?;
        let authenticated = runtime
            .mcp_dispatch_context(&credential.credential)
            .ok_or_else(|| {
                ProtocolError::new(
                    ErrorCode::OwnershipUnknown,
                    "agent caller provenance is unknown",
                )
            })?;
        if authenticated.workspace_id != workspace {
            return Err(ProtocolError::new(
                ErrorCode::OwnershipUnknown,
                "agent caller does not belong to this workspace",
            ));
        }
        if action == DispatchToolAction::ArtifactPublish {
            let scope = authenticated.terminal_scope;
            drop(runtime);
            let session_id = scope.session_id.ok_or_else(|| {
                ProtocolError::new(
                    ErrorCode::PermissionDenied,
                    "artifact publishing requires a session",
                )
            })?;
            let sessions = bound.sessions().lock().map_err(|_| {
                ProtocolError::new(ErrorCode::Unavailable, "session owner unavailable")
            })?;
            let current = sessions
                .resolve_scope(workspace, session_id, scope.worktree_id)
                .map_err(|_| {
                    ProtocolError::new(
                        ErrorCode::OwnershipUnknown,
                        "artifact session is unavailable",
                    )
                })?;
            let spec = serde_json::from_value(payload).map_err(|_| {
                ProtocolError::new(
                    ErrorCode::InvalidArgument,
                    "invalid artifact_publish payload",
                )
            })?;
            let path = usagi_core::infrastructure::artifacts::publish(
                bound.tenant.root(),
                &current.path,
                spec,
            )
            .map_err(|error| {
                ProtocolError::new(
                    ErrorCode::InvalidArgument,
                    format!("could not publish artifact: {error}"),
                )
            })?;
            return Ok((ResponseOutcome::Ok, serde_json::json!({"path":path})));
        }
        let parent_dispatch_run = authenticated.run_id;
        let creator_continuation = authenticated.continuation;
        if matches!(
            action,
            DispatchToolAction::TerminalList | DispatchToolAction::TerminalRead
        ) {
            let scope = authenticated.terminal_scope;
            drop(runtime);
            let terminal = terminal.lock().map_err(|_| {
                ProtocolError::new(ErrorCode::Unavailable, "terminal owner is unavailable")
            })?;
            return match action {
                DispatchToolAction::TerminalList => {
                    if payload.as_object().is_none_or(|object| !object.is_empty()) {
                        Err(ProtocolError::new(
                            ErrorCode::InvalidArgument,
                            "terminal_list accepts no arguments",
                        ))
                    } else {
                        let terminals = terminal
                            .inventory(&scope)
                            .into_iter()
                            .map(|entry| {
                                serde_json::json!({
                                    "terminal_id": entry.terminal.terminal_id,
                                    "live": entry.live,
                                })
                            })
                            .collect::<Vec<_>>();
                        Ok((
                            ResponseOutcome::Ok,
                            serde_json::json!({"terminals": terminals}),
                        ))
                    }
                }
                DispatchToolAction::TerminalRead => {
                    let input =
                        serde_json::from_value::<TerminalReadPayload>(payload).map_err(|_| {
                            ProtocolError::new(
                                ErrorCode::InvalidArgument,
                                "invalid terminal_read payload",
                            )
                        })?;
                    if !(1..=usagi_core::usecase::terminal_observation::TERMINAL_READ_MAX_LINES)
                        .contains(&input.lines)
                    {
                        return Err(ProtocolError::new(
                            ErrorCode::InvalidArgument,
                            "terminal read line limit is out of range",
                        ));
                    }
                    let reference = terminal
                        .inventory(&scope)
                        .into_iter()
                        .find(|entry| entry.terminal.terminal_id == input.terminal_id)
                        .map(|entry| entry.terminal)
                        .ok_or_else(|| {
                            ProtocolError::new(
                                ErrorCode::NotFound,
                                "terminal was not found in the caller scope",
                            )
                        })?;
                    let snapshot = terminal.inspect(&reference)?;
                    let observation =
                        usagi_daemon::usecase::terminal_inspection::inspect_terminal(
                            snapshot,
                            input.lines,
                        )
                        .map_err(|error| match error {
                            usagi_daemon::usecase::terminal_inspection::TerminalInspectionError::InvalidLineLimit => {
                                ProtocolError::new(
                                    ErrorCode::InvalidArgument,
                                    "terminal read line limit is out of range",
                                )
                            }
                            usagi_daemon::usecase::terminal_inspection::TerminalInspectionError::InvalidCheckpoint(_) => {
                                ProtocolError::new(
                                    ErrorCode::OwnershipUnknown,
                                    "terminal snapshot is unavailable",
                                )
                            }
                        })?;
                    Ok((ResponseOutcome::Ok, serde_json::json!(observation)))
                }
                _ => unreachable!("terminal action was matched above"),
            };
        }
        let caller = authenticated.caller;
        let store = runtime.dispatch_store().clone();
        let launch_provenance = if matches!(
            action,
            DispatchToolAction::AgentPeers
                | DispatchToolAction::SessionGet
                | DispatchToolAction::AgentList
                | DispatchToolAction::AgentGet
        ) {
            runtime.agent_launch_provenance(workspace)?
        } else {
            std::collections::BTreeMap::new()
        };
        drop(runtime);
        if matches!(
            action,
            DispatchToolAction::AgentPeers
                | DispatchToolAction::AgentMessage
                | DispatchToolAction::AgentMessages
                | DispatchToolAction::AgentMessageAck
        ) {
            let mut response = usagi_daemon::usecase::peer_messages::handle(
                &store,
                workspace,
                &caller,
                parent_dispatch_run,
                action,
                payload,
            )?;
            if let Some(peers) = response
                .get_mut("agents")
                .and_then(serde_json::Value::as_array_mut)
            {
                for peer in peers {
                    let id = peer
                        .get("agent_id")
                        .cloned()
                        .and_then(|value| serde_json::from_value::<AgentId>(value).ok());
                    peer["launch_provenance"] =
                        serde_json::json!(id.and_then(|id| launch_provenance.get(&id)));
                }
            }
            if action == DispatchToolAction::AgentMessage
                && let Some(recipient) = response
                    .get("message")
                    .and_then(|message| message.get("to_agent_id"))
                    .cloned()
                    .and_then(|id| serde_json::from_value::<AgentId>(id).ok())
                && let Some(session) = caller.session_id
                && let Ok(mut runtime) = agent.lock()
            {
                let _ = runtime.notify_peer(workspace, session, recipient);
            }
            return Ok((ResponseOutcome::Ok, response));
        }
        let owned_sessions = bound
            .sessions()
            .lock()
            .map_err(|_| {
                ProtocolError::new(ErrorCode::Unavailable, "session runtime is unavailable")
            })?
            .created_session_ids(&caller)
            .map_err(|_| {
                ProtocolError::new(ErrorCode::Unavailable, "session ownership is unavailable")
            })?;
        let task_for = |agent_id: AgentId| -> Result<serde_json::Value, ProtocolError> {
            let mut runs = store
                .runs()
                .map_err(|_| {
                    ProtocolError::new(ErrorCode::Unavailable, "dispatch state is unavailable")
                })?
                .into_iter()
                .filter(|run| run.agent_id == agent_id)
                .collect::<Vec<_>>();
            runs.sort_by_key(|run| run.started_at);
            Ok(runs
                .last()
                .map_or(serde_json::Value::Null, |run| serde_json::json!(run)))
        };
        let session_snapshot = || {
            bound
                .sessions()
                .lock()
                .map_err(|_| {
                    ProtocolError::new(ErrorCode::Unavailable, "session runtime is unavailable")
                })?
                .snapshot()
                .map_err(|_| {
                    ProtocolError::new(
                        ErrorCode::Unavailable,
                        "daemon could not read managed sessions",
                    )
                })
        };
        match action {
            DispatchToolAction::Dispatch | DispatchToolAction::AgentHandoff => {
                let handoff = action == DispatchToolAction::AgentHandoff;
                let handoff_snapshot = handoff.then(session_snapshot).transpose()?;
                let payload = if let Some(snapshot) = &handoff_snapshot {
                    usagi_daemon::usecase::peer_messages::handoff_payload(
                        &caller, snapshot, payload,
                    )?
                } else {
                    payload
                };
                let input = serde_json::from_value::<DispatchPayload>(payload).map_err(|_| {
                    ProtocolError::new(
                        ErrorCode::InvalidArgument,
                        "invalid session_dispatch payload",
                    )
                })?;
                let selected = if let Some(id) = input.agent.get("id") {
                    if input.agent.as_object().is_none_or(|value| value.len() != 1) {
                        return Err(ProtocolError::new(
                            ErrorCode::InvalidArgument,
                            "agent selector must use exactly one branch",
                        ));
                    }
                    DispatchAgentIntent::Existing {
                        agent_id: serde_json::from_value(id.clone()).map_err(|_| {
                            ProtocolError::new(ErrorCode::InvalidArgument, "invalid agent id")
                        })?,
                    }
                } else {
                    let object = input
                        .agent
                        .as_object()
                        .filter(|value| value.len() == 2)
                        .ok_or_else(|| {
                            ProtocolError::new(
                                ErrorCode::InvalidArgument,
                                "agent selector must use exactly one branch",
                            )
                        })?;
                    let runtime = object
                        .get("runtime")
                        .cloned()
                        .and_then(|value| serde_json::from_value::<AgentProfileId>(value).ok())
                        .ok_or_else(|| {
                            ProtocolError::new(ErrorCode::InvalidArgument, "invalid agent runtime")
                        })?;
                    let model = object
                        .get("model")
                        .cloned()
                        .and_then(|value| serde_json::from_value::<ModelSelector>(value).ok())
                        .ok_or_else(|| {
                            ProtocolError::new(ErrorCode::InvalidArgument, "invalid agent model")
                        })?;
                    DispatchAgentIntent::New { runtime, model }
                };
                let session_name = input.session.name;
                let requested_role = input.session.role;
                if !handoff {
                    bound
                        .sessions()
                        .lock()
                        .map_err(|_| {
                            ProtocolError::new(
                                ErrorCode::Unavailable,
                                "session runtime is unavailable",
                            )
                        })?
                        .authorize_create_or_reuse(&session_name, &caller)
                        .map_err(|error| {
                            let code = if matches!(error, SessionRuntimeError::PermissionDenied) {
                                ErrorCode::PermissionDenied
                            } else {
                                ErrorCode::Unavailable
                            };
                            ProtocolError::new(code, error.safe_message())
                        })?;
                }
                let _delegation_permit = if handoff {
                    None
                } else {
                    Some(
                        authorize_delegation(
                            bound,
                            agent,
                            &caller,
                            Some(&serde_json::json!(requested_role)),
                            Some(&session_name),
                            Some(&operation_id),
                        )
                        .map_err(|error| {
                            ProtocolError::new(ErrorCode::PermissionDenied, error.safe_message())
                        })?,
                    )
                };
                if !handoff
                    && let DispatchAgentIntent::New {
                        ref runtime,
                        ref model,
                    } = selected
                {
                    agent
                        .lock()
                        .map_err(|_| {
                            ProtocolError::new(ErrorCode::Unavailable, "agent owner is unavailable")
                        })?
                        .preflight_dispatch(
                            &operation_id,
                            &input.prompt,
                            runtime,
                            model,
                            bound.tenant.root(),
                        )?;
                }
                let created_body = if let Some(snapshot) = handoff_snapshot {
                    snapshot
                } else {
                    perform_create(
                        bound.sessions(),
                        &SystemGit,
                        &operation_id,
                        &serde_json::json!({
                        "name": session_name,
                        "role": requested_role,
                        "parent_session_id": caller.session_id,
                        "creator_agent_id": caller.agent_id,
                        "creator_continuation": creator_continuation,
                        }),
                    )
                    .map_err(|error| {
                        let code = match &error {
                            SessionRuntimeError::PermissionDenied => ErrorCode::PermissionDenied,
                            SessionRuntimeError::RoleConflict(..) => ErrorCode::RevisionConflict,
                            _ => ErrorCode::InvalidArgument,
                        };
                        ProtocolError::new(code, error.safe_message())
                    })?
                    .body
                };
                let (session_id, parent_session_id) =
                    session_lineage_by_name(&created_body, &session_name).ok_or_else(|| {
                        ProtocolError::new(
                            ErrorCode::Unavailable,
                            "created session is not available",
                        )
                    })?;
                if !handoff {
                    agent
                        .lock()
                        .map_err(|_| {
                            ProtocolError::new(ErrorCode::Unavailable, "agent owner is unavailable")
                        })?
                        .dispatch_store()
                        .record_session_parent(workspace, session_id, parent_session_id)
                        .map_err(|_| {
                            ProtocolError::new(
                                ErrorCode::Unavailable,
                                "session parentage is unavailable",
                            )
                        })?;
                }
                let reserved_worker = if handoff {
                    Some(
                        agent
                            .lock()
                            .map_err(|_| {
                                ProtocolError::new(
                                    ErrorCode::Unavailable,
                                    "agent owner is unavailable",
                                )
                            })?
                            .plan_peer_worker(&operation_id, workspace, &caller, &selected)?,
                    )
                } else {
                    None
                };
                let scope = bound.scope_resolver();
                let dispatch_intent = DispatchIntent {
                    workspace,
                    session_name: session_name.clone(),
                    caller,
                    agent: selected,
                    prompt: input.prompt,
                };
                let admission = dispatch_agent_after_preflight(
                    agent,
                    &operation_id,
                    &dispatch_intent,
                    session_id,
                    &scope,
                    reserved_worker.as_ref(),
                    launch_context(
                        AgentLaunchSource::Mcp,
                        if handoff {
                            AgentLaunchEntry::AgentHandoff
                        } else {
                            AgentLaunchEntry::SessionDispatch
                        },
                        context.launch_client,
                        Some(&dispatch_intent.caller),
                        Some(parent_dispatch_run),
                    ),
                )?;
                let runtime = agent.lock().map_err(|_| {
                    ProtocolError::new(ErrorCode::Unavailable, "agent owner is unavailable")
                })?;
                let run_id = OperationId::parse(&admission.operation_id)
                    .map_err(|_| ProtocolError::new(ErrorCode::Internal, "invalid admitted run"))?;
                let run = runtime
                    .dispatch_store()
                    .runs()
                    .map_err(|_| {
                        ProtocolError::new(ErrorCode::Unavailable, "dispatch state is unavailable")
                    })?
                    .into_iter()
                    .find(|run| run.run_id == run_id)
                    .ok_or_else(|| {
                        ProtocolError::new(
                            ErrorCode::Unavailable,
                            "admitted dispatch is unavailable",
                        )
                    })?;
                Ok((
                    ResponseOutcome::Accepted {
                        operation_id: usagi_core::infrastructure::ipc::OperationId(
                            admission.operation_id.clone(),
                        ),
                        operation_revision: admission.revision,
                    },
                    serde_json::json!({"run_id": admission.operation_id, "session": session_name, "agent_id": run.agent_id, "terminal": admission.terminal, "completed": admission.completed}),
                ))
            }
            DispatchToolAction::SessionGet => {
                let input = serde_json::from_value::<SessionPayload>(payload).map_err(|_| {
                    ProtocolError::new(ErrorCode::InvalidArgument, "invalid session_get payload")
                })?;
                let snapshot = session_snapshot()?;
                let session_id = session_id_by_name(&snapshot, &input.name).ok_or_else(|| {
                    ProtocolError::new(ErrorCode::InvalidArgument, "session was not found")
                })?;
                if !owned_sessions.contains(&session_id) {
                    return Err(ProtocolError::new(
                        ErrorCode::PermissionDenied,
                        "caller did not create the target session",
                    ));
                }
                let agents = store.agents_in_workspace(workspace).map_err(|_| ProtocolError::new(ErrorCode::Unavailable, "dispatch state is unavailable"))?.into_iter().filter(|item| item.session_id == Some(session_id)).map(|item| Ok(serde_json::json!({"agent_id": item.agent_id, "runtime": item.runtime, "model": item.model, "status": item.status, "task": task_for(item.agent_id)?, "launch_provenance": launch_provenance.get(&item.agent_id)}))).collect::<Result<Vec<_>, ProtocolError>>()?;
                let session_metadata = snapshot
                    .get("sessions")
                    .and_then(serde_json::Value::as_array)
                    .and_then(|items| {
                        items.iter().find(|item| {
                            item.get("session_id") == Some(&serde_json::json!(session_id))
                        })
                    });
                let role_id = session_metadata
                    .and_then(|item| item.get("role_id"))
                    .cloned()
                    .unwrap_or(serde_json::Value::Null);
                let role_summary = session_metadata
                    .and_then(|item| item.get("role_summary"))
                    .cloned()
                    .unwrap_or(serde_json::Value::Null);
                Ok((
                    ResponseOutcome::Ok,
                    serde_json::json!({"session": input.name, "role_id": role_id, "role_summary": role_summary, "agents": agents}),
                ))
            }
            DispatchToolAction::AgentList => {
                let session = payload
                    .get("session")
                    .and_then(serde_json::Value::as_str)
                    .map(|name| {
                        let snapshot = session_snapshot()?;
                        session_id_by_name(&snapshot, name).ok_or_else(|| {
                            ProtocolError::new(ErrorCode::InvalidArgument, "session was not found")
                        })
                    })
                    .transpose()?;
                if session.is_some_and(|session| !owned_sessions.contains(&session)) {
                    return Err(ProtocolError::new(
                        ErrorCode::PermissionDenied,
                        "caller did not create the target session",
                    ));
                }
                let status = payload
                    .get("status")
                    .cloned()
                    .map(serde_json::from_value::<AgentStatus>)
                    .transpose()
                    .map_err(|_| {
                        ProtocolError::new(ErrorCode::InvalidArgument, "invalid agent status")
                    })?;
                let agents = store.agents_in_workspace(workspace).map_err(|_| ProtocolError::new(ErrorCode::Unavailable, "dispatch state is unavailable"))?.into_iter().filter(|item| item.session_id.is_some_and(|id| owned_sessions.contains(&id)) && session.is_none_or(|id| item.session_id == Some(id)) && status.is_none_or(|value| item.status == value)).map(|item| Ok(serde_json::json!({"agent_id": item.agent_id, "session_id": item.session_id, "runtime": item.runtime, "model": item.model, "status": item.status, "task": task_for(item.agent_id)?, "launch_provenance": launch_provenance.get(&item.agent_id)}))).collect::<Result<Vec<_>, ProtocolError>>()?;
                Ok((ResponseOutcome::Ok, serde_json::json!({"agents": agents})))
            }
            DispatchToolAction::AgentGet => {
                let input = serde_json::from_value::<AgentIdPayload>(payload).map_err(|_| {
                    ProtocolError::new(ErrorCode::InvalidArgument, "invalid agent_get payload")
                })?;
                let item = store
                    .agent_in_workspace(workspace, input.agent_id)
                    .map_err(|_| {
                        ProtocolError::new(ErrorCode::Unavailable, "dispatch state is unavailable")
                    })?
                    .ok_or_else(|| {
                        ProtocolError::new(ErrorCode::InvalidArgument, "agent was not found")
                    })?;
                if item
                    .session_id
                    .is_none_or(|session| !owned_sessions.contains(&session))
                {
                    return Err(ProtocolError::new(
                        ErrorCode::PermissionDenied,
                        "caller did not create the target session",
                    ));
                }
                let runs = store
                    .runs()
                    .map_err(|_| {
                        ProtocolError::new(ErrorCode::Unavailable, "dispatch state is unavailable")
                    })?
                    .into_iter()
                    .filter(|run| run.agent_id == item.agent_id)
                    .collect::<Vec<_>>();
                Ok((
                    ResponseOutcome::Ok,
                    serde_json::json!({"agent": item, "runs": runs, "launch_provenance": launch_provenance.get(&item.agent_id)}),
                ))
            }
            DispatchToolAction::AgentComplete | DispatchToolAction::AgentFail => {
                let input = serde_json::from_value::<ReportPayload>(payload).map_err(|_| {
                    ProtocolError::new(ErrorCode::InvalidArgument, "invalid agent report payload")
                })?;
                if input
                    .result
                    .as_ref()
                    .and_then(|r| r.artifact.as_deref())
                    .is_some_and(|p| {
                        !usagi_core::domain::attention::PrimaryResult::valid_artifact(p)
                    })
                {
                    return Err(ProtocolError::new(
                        ErrorCode::InvalidArgument,
                        "invalid primary artifact path",
                    ));
                }
                if input.summary.trim().is_empty() {
                    return Err(ProtocolError::new(
                        ErrorCode::InvalidArgument,
                        "report summary must not be empty",
                    ));
                }
                let kind = if action == DispatchToolAction::AgentComplete {
                    InboxKind::Completed
                } else {
                    InboxKind::Failed
                };
                let summary = input
                    .error
                    .filter(|_| kind == InboxKind::Failed)
                    .map_or(input.summary.clone(), |error| {
                        format!("{}: {error}", input.summary)
                    });
                let mut runtime = agent.lock().map_err(|_| {
                    ProtocolError::new(ErrorCode::Unavailable, "agent owner is unavailable")
                })?;
                let delivery = runtime.report_from_mcp(
                    &credential.credential,
                    input.run_id,
                    kind,
                    summary,
                    input.result,
                )?;
                drop(runtime);
                // A retry can repair a failed projection, but only the first
                // durable report can supply the PR for this run.
                let reported_pr = delivery
                    .committed
                    .as_ref()
                    .filter(|message| {
                        kind == InboxKind::Completed && message.kind == InboxKind::Completed
                    })
                    .and_then(|message| message.result.as_ref())
                    .and_then(|result| result.pr.as_deref());
                project_reported_pr(pr_inventory, delivery.worker.session_id, reported_pr)
                    .inspect_err(|_| ErrorLog::record("reported PR projection failed"))?;

                Ok((
                    ResponseOutcome::Ok,
                    serde_json::json!({
                        "delivered_to": delivery.delivered_to,
                        "already_reported": !delivery.accepted,
                    }),
                ))
            }
            DispatchToolAction::AgentInbox => {
                let input = serde_json::from_value::<InboxPayload>(payload).map_err(|_| {
                    ProtocolError::new(ErrorCode::InvalidArgument, "invalid agent_inbox payload")
                })?;
                let page = store
                    .inbox_page(
                        &caller,
                        input
                            .cursor
                            .map(|next_sequence| InboxCursor { next_sequence }),
                        input.limit.unwrap_or(INBOX_PAGE_MAX),
                        input.unread_only,
                        input.since,
                    )
                    .map_err(|error| map_inbox_query_error(&error))?;
                Ok((
                    ResponseOutcome::Ok,
                    serde_json::json!({
                        "messages": page.messages,
                        "next_cursor": page.next_cursor.next_sequence,
                        "has_more": page.has_more,
                    }),
                ))
            }
            DispatchToolAction::AgentInboxAck => {
                let input = serde_json::from_value::<InboxAckPayload>(payload).map_err(|_| {
                    ProtocolError::new(
                        ErrorCode::InvalidArgument,
                        "invalid agent_inbox_ack payload",
                    )
                })?;
                let cursor = store
                    .ack_inbox(
                        &caller,
                        InboxCursor {
                            next_sequence: input.cursor,
                        },
                    )
                    .map_err(|error| map_inbox_query_error(&error))?;
                Ok((
                    ResponseOutcome::Ok,
                    serde_json::json!({"acked_cursor": cursor.next_sequence}),
                ))
            }
            _ => Err(ProtocolError::new(
                ErrorCode::InvalidArgument,
                "invalid agent tool action",
            )),
        }
    })();
    match response {
        Ok((outcome, body)) => envelope(hello, request_id, outcome, body),
        Err(error) => envelope(
            hello,
            request_id,
            usagi_core::infrastructure::ipc::ResponseOutcome::Error(error),
            serde_json::Value::Null,
        ),
    }
}

#[coverage(off)] // coverage: reason=composition owner=daemon expires=2027-01-31 tests=pr_snapshot_events_cover_success_scoped_and_lane_errors
pub(super) fn project_reported_pr(
    inventory: &SharedPrInventory,
    session: Option<SessionId>,
    candidate: Option<&str>,
) -> Result<(), usagi_core::infrastructure::ipc::ProtocolError> {
    use usagi_core::infrastructure::ipc::{ErrorCode, ProtocolError};

    let (Some(session), Some(candidate)) = (session, candidate) else {
        return Ok(());
    };
    inventory
        .lock()
        .map_err(|_| ProtocolError::new(ErrorCode::Unavailable, "PR inventory is unavailable"))?
        .observe_reported(session, candidate)
        .map_err(|_| ProtocolError::new(ErrorCode::Unavailable, "PR projection is unavailable"))?;
    Ok(())
}

pub(super) fn map_inbox_query_error(
    error: &anyhow::Error,
) -> usagi_core::infrastructure::ipc::ProtocolError {
    use usagi_core::infrastructure::ipc::{ErrorCode, ProtocolError};

    let message = error.to_string();
    if message.starts_with("dispatch inbox cursor")
        || message.starts_with("dispatch inbox ACK cursor")
        || message.starts_with("dispatch inbox page limit")
    {
        ProtocolError::new(ErrorCode::InvalidArgument, message)
    } else {
        ProtocolError::new(ErrorCode::Unavailable, "dispatch inbox is unavailable")
    }
}

/// PR events are deliberately only hints; the IPC request always returns this
/// durable snapshot so reconnects and dropped events converge without replay.
#[coverage(off)] // coverage: reason=composition owner=daemon expires=2027-01-31 tests=pr_snapshot_events_cover_success_scoped_and_lane_errors
pub(super) fn dispatch_pr_snapshot(
    inventory: &SharedPrInventory,
    request_id: usagi_core::infrastructure::ipc::RequestId,
    request: DaemonRequest,
    hello: &usagi_core::infrastructure::ipc::ServerHello,
) -> usagi_core::infrastructure::ipc::Envelope {
    use usagi_core::infrastructure::ipc::{DaemonRequest, PrAction};
    use usagi_core::infrastructure::ipc::{ErrorCode, ProtocolError, ResponseOutcome};
    let result = match request {
        DaemonRequest::Pr {
            action: PrAction::Snapshot,
            payload,
        } => inventory
            .lock()
            .ok()
            .and_then(|mut projector| projector.snapshot(payload.session_id).ok())
            .and_then(|snapshot| serde_json::to_value(snapshot).ok()),
        DaemonRequest::PrBatch { payload } => inventory
            .lock()
            .ok()
            .and_then(|mut projector| projector.snapshots(&payload.session_ids).ok())
            .and_then(|snapshots| serde_json::to_value(snapshots).ok()),
        DaemonRequest::PrDismiss { payload } => inventory
            .lock()
            .ok()
            .and_then(|mut projector| {
                projector.dismiss(payload.session_id, &payload.url).ok()?;
                projector.snapshot(payload.session_id).ok()
            })
            .and_then(|snapshot| serde_json::to_value(snapshot).ok()),
        _ => None,
    };
    let (outcome, body) = result.map_or_else(
        || {
            (
                ResponseOutcome::Error(ProtocolError::new(
                    ErrorCode::InvalidArgument,
                    "invalid PR snapshot request",
                )),
                serde_json::json!(null),
            )
        },
        |snapshot| (ResponseOutcome::Ok, snapshot),
    );
    usagi_core::infrastructure::ipc::Envelope {
        protocol: hello.protocol,
        daemon_generation: hello.daemon_generation.clone(),
        kind: usagi_core::infrastructure::ipc::EnvelopeKind::Response {
            request_id,
            outcome,
            body,
        },
    }
}

/// Handles the decision subset of the MCP dispatch registry.  The MCP payload
/// never carries an owner: it is reconstructed from the one active durable
/// dispatch binding.  Ambiguity is deliberately fail-closed, preventing an
/// agent from choosing another workspace, caller, or run.
#[derive(Debug)]
pub(super) enum UserDecisionDispatchError {
    Decision(usagi_core::domain::user_decision::UserDecisionError),
    Transport(usagi_core::infrastructure::store::user_decision::UserDecisionPageError),
}

impl From<usagi_core::domain::user_decision::UserDecisionError> for UserDecisionDispatchError {
    fn from(error: usagi_core::domain::user_decision::UserDecisionError) -> Self {
        Self::Decision(error)
    }
}

#[allow(clippy::too_many_lines)] // The complete wire-to-store error mapping is one atomic routing contract.
#[coverage(off)] // coverage: reason=composition owner=daemon expires=2027-01-31 tests=production_user_decision_round_trip_reaches_the_original_caller
pub(super) fn dispatch_user_decision(
    agent: &SharedAgentRuntime,
    bound: &ConnectionWorkspace,
    store: &UserDecisionStore,
    request_id: usagi_core::infrastructure::ipc::RequestId,
    request: DaemonRequest,
    body: &serde_json::Value,
    hello: &usagi_core::infrastructure::ipc::ServerHello,
) -> usagi_core::infrastructure::ipc::Envelope {
    use chrono::Utc;
    use usagi_core::domain::id::UserDecisionId;
    use usagi_core::domain::user_decision::{
        UserDecision, UserDecisionAnswer, UserDecisionError, UserDecisionStatus,
    };
    use usagi_core::infrastructure::ipc::{ErrorCode, ProtocolError, ResponseOutcome};

    #[derive(Deserialize)]
    struct RequestPayload {
        title: String,
        prompt: String,
        options: Vec<usagi_core::domain::user_decision::UserDecisionOption>,
        #[serde(default)]
        allow_freeform: bool,
        #[serde(default)]
        allow_comment: bool,
        #[serde(default)]
        require_confirmation: bool,
        #[serde(default)]
        recommendation: Option<usagi_core::domain::user_decision::UserDecisionRecommendation>,
        #[serde(default)]
        selection_limits: Option<usagi_core::domain::user_decision::UserDecisionSelectionLimits>,
        #[serde(default)]
        selection_mode: usagi_core::domain::user_decision::UserDecisionSelectionMode,
        #[serde(default)]
        context: Vec<usagi_core::domain::user_decision::UserDecisionContext>,
        #[serde(default)]
        expires_at: Option<chrono::DateTime<Utc>>,
        #[serde(default)]
        idempotency_key: Option<String>,
    }
    #[derive(Deserialize)]
    struct DecisionIdPayload {
        decision_id: UserDecisionId,
    }
    #[derive(Deserialize)]
    struct ResolvePayload {
        decision_id: UserDecisionId,
        answer: UserDecisionAnswer,
    }

    let parsed = match request {
        DaemonRequest::DispatchTool {
            action,
            payload,
            caller_context,
            ..
        } => Some((action, payload, caller_context, false, false)),
        DaemonRequest::UserDecision { action, payload } => {
            use usagi_core::infrastructure::ipc::TuiUserDecisionAction;
            let list_all = action == TuiUserDecisionAction::ListAll;
            let action = match action {
                TuiUserDecisionAction::Get => DispatchToolAction::UserDecisionGet,
                TuiUserDecisionAction::List | TuiUserDecisionAction::ListAll => {
                    DispatchToolAction::UserDecisionList
                }
                TuiUserDecisionAction::Resolve => DispatchToolAction::UserDecisionResolve,
                TuiUserDecisionAction::Cancel => DispatchToolAction::UserDecisionCancel,
                // The human receipt lane explicitly discards an answer;
                // it never acknowledges delivery on the agent's behalf.
                TuiUserDecisionAction::Discard => DispatchToolAction::UserDecisionAck,
            };
            Some((action, payload, None, true, list_all))
        }
        _ => None,
    };
    let Some((action, payload, caller_context, tui_access, list_all)) = parsed else {
        return usagi_daemon::presentation::ipc::reject_unhandled_request(
            request_id,
            body.clone(),
            hello,
        );
    };
    if !action.is_user_decision() {
        return usagi_daemon::presentation::ipc::reject_unhandled_request(
            request_id,
            body.clone(),
            hello,
        );
    }
    if let Err(error) = usagi_core::infrastructure::ipc::require_user_decision_delivery(
        hello.protocol,
        &hello.capabilities,
    ) {
        return envelope(
            hello,
            request_id,
            ResponseOutcome::Error(error),
            serde_json::Value::Null,
        );
    }

    let workspace = (|| -> Result<_, ProtocolError> {
        bound
            .sessions()
            .lock()
            .map_err(|_| {
                ProtocolError::new(ErrorCode::Unavailable, "session runtime is unavailable")
            })?
            .workspace_id()
            .map_err(|_| {
                ProtocolError::new(
                    ErrorCode::Unavailable,
                    "daemon could not read managed sessions",
                )
            })
    })();
    let owners = workspace.and_then(|workspace| -> Result<_, ProtocolError> {
        if tui_access {
            // Only the human surface may address a decision in another
            // workspace. MCP selectors never override credential provenance.
            let workspace = payload.get("workspace").map_or(Ok(workspace), |value| {
                serde_json::from_value(value.clone()).map_err(|_| {
                    ProtocolError::new(ErrorCode::InvalidArgument, "invalid decision workspace")
                })
            })?;
            return Ok((workspace, None));
        }
        let runtime = agent.lock().map_err(|_| {
            ProtocolError::new(ErrorCode::Unavailable, "agent owner is unavailable")
        })?;
        let credential = caller_context.as_ref().ok_or_else(|| {
            ProtocolError::new(
                ErrorCode::OwnershipUnknown,
                "decision caller provenance is unknown",
            )
        })?;
        let owners = runtime.mcp_user_decision_owners(&credential.credential)?;
        if owners.is_empty() || owners.iter().any(|owner| owner.workspace_id != workspace) {
            return Err(ProtocolError::new(
                ErrorCode::OwnershipUnknown,
                "decision caller does not belong to this workspace",
            ));
        }
        Ok((workspace, Some(owners)))
    });
    let response = owners.and_then(|(workspace, owners)| {
        if action == DispatchToolAction::UserDecisionList {
            use usagi_core::infrastructure::store::user_decision::UserDecisionScope;
            let scope = if let Some(owners) = owners.as_deref() {
                UserDecisionScope::Owners(owners)
            } else if list_all {
                UserDecisionScope::All
            } else {
                UserDecisionScope::Workspace(workspace)
            };
            return user_decision_page::response(store, hello, &request_id, workspace, scope, payload);
        }
        let overhead = serde_json::to_vec(&envelope(hello, request_id.clone(), ResponseOutcome::Ok, serde_json::Value::Null))
            .expect("JSON envelope").len() - 4;
        let budget = (hello.limits.max_frame_bytes as usize)
            .min(usagi_core::infrastructure::ipc::DEFAULT_MAX_FRAME_BYTES).saturating_sub(overhead);
        if budget < 2048 {
            return Err(ProtocolError::new(ErrorCode::ResourceExhausted, "decision response envelope leaves insufficient frame space"));
        }
        let cursor: Option<usagi_core::infrastructure::ipc::UserDecisionCursor> =
            serde_json::from_value(payload.get("cursor").cloned().unwrap_or(serde_json::Value::Null))
                .map_err(|_| ProtocolError::new(ErrorCode::InvalidArgument, "invalid decision cursor"))?;
        if cursor.is_some() && action != DispatchToolAction::UserDecisionGet {
            return Err(ProtocolError::new(ErrorCode::InvalidArgument, "only get accepts a decision cursor"));
        }
        let render = |decision: &UserDecision| {
            usagi_core::infrastructure::store::user_decision::wire::response(decision, cursor.as_ref(), budget)
                .map_err(UserDecisionDispatchError::Transport)
        };
        let request_owners = owners.clone();
        let decision_for = |id| -> Result<UserDecision, UserDecisionError> {
            let decision = store
                .get(workspace, id)
                .map_err(|_| UserDecisionError::Terminal)?
                .ok_or(UserDecisionError::Terminal)?;
            if request_owners
                .as_ref()
                .is_some_and(|expected| !expected.contains(&decision.owner))
            {
                return Err(UserDecisionError::Terminal);
            }
            Ok(decision)
        };
        let now = Utc::now();
        let result = (|| -> Result<serde_json::Value, UserDecisionDispatchError> {
            match action {
                DispatchToolAction::UserDecisionRequest => {
                    let owners = owners.ok_or(UserDecisionError::Terminal)?;
                    let owner = owners.first().cloned().ok_or(UserDecisionError::Terminal)?;
                    let input = serde_json::from_value::<RequestPayload>(payload)
                        .map_err(|_| UserDecisionError::Terminal)?;
                    let decision = store
                        .create_with_default_expiry_for_owners(UserDecision {
                            decision_id: UserDecisionId::new(),
                            owner,
                            title: input.title,
                            prompt: input.prompt,
                            options: input.options,
                            allow_freeform: input.allow_freeform,
                            allow_comment: input.allow_comment,
                            require_confirmation: input.require_confirmation,
                            recommendation: input.recommendation,
                            selection_limits: input.selection_limits,
                            selection_mode: input.selection_mode,
                            context: input.context,
                            expires_at: input.expires_at,
                            idempotency_key: input.idempotency_key,
                            status: UserDecisionStatus::Pending,
                            answer: None,
                            created_at: now,
                            resolved_at: None,
                        }, &owners)
                        .map_err(|_| UserDecisionError::Terminal)??;
                    render(&decision)
                }
                DispatchToolAction::UserDecisionGet => {
                    let input = serde_json::from_value::<DecisionIdPayload>(payload)
                        .map_err(|_| UserDecisionError::Terminal)?;
                    let decision = decision_for(input.decision_id)?;
                    render(&decision)
                }
                DispatchToolAction::UserDecisionAck => {
                    let input = serde_json::from_value::<DecisionIdPayload>(payload)
                        .map_err(|_| UserDecisionError::InvalidRequest)?;
                    if tui_access {
                        store.discard_answer(workspace, input.decision_id)
                            .map_err(|_| UserDecisionError::Terminal)??;
                        return Ok(serde_json::json!({"decision_id":input.decision_id,"discarded":true}));
                    }
                    let decision = decision_for(input.decision_id)?;
                    if decision.status != UserDecisionStatus::Resolved {
                        return Err(UserDecisionError::Terminal.into());
                    }
                    store.ack_event(input.decision_id).map_err(|_| UserDecisionError::Terminal)?;
                    Ok(serde_json::json!({"decision_id": input.decision_id, "acknowledged": true}))
                }
                DispatchToolAction::UserDecisionResolve => {
                    let input = serde_json::from_value::<ResolvePayload>(payload)
                        .map_err(|_| UserDecisionError::Terminal)?;
                    let _ = decision_for(input.decision_id)?;
                    let decision = store
                        .resolve(workspace, input.decision_id, input.answer, now)
                        .map_err(|_| UserDecisionError::Terminal)??;
                    render(&decision)
                }
                DispatchToolAction::UserDecisionCancel | DispatchToolAction::UserDecisionExpire => {
                    let input = serde_json::from_value::<DecisionIdPayload>(payload)
                        .map_err(|_| UserDecisionError::Terminal)?;
                    let _ = decision_for(input.decision_id)?;
                    let status = if action == DispatchToolAction::UserDecisionCancel {
                        UserDecisionStatus::Cancelled
                    } else {
                        UserDecisionStatus::Expired
                    };
                    let decision = store
                        .terminal(workspace, input.decision_id, status, now)
                        .map_err(|_| UserDecisionError::Terminal)??;
                    render(&decision)
                }
                _ => unreachable!(),
            }
        })();
        let value = result.map_err(|error| {
            let (code, message) = match error {
                UserDecisionDispatchError::Transport(error) => return user_decision_page::page_error(error),
                UserDecisionDispatchError::Decision(UserDecisionError::IdempotencyConflict) => (
                    ErrorCode::IdempotencyConflict,
                    "decision idempotency key conflicts",
                ),
                UserDecisionDispatchError::Decision(UserDecisionError::IdempotencyExpired) => (
                    ErrorCode::IdempotencyExpired,
                    "decision idempotency result is no longer retained; use a new key for a new request",
                ),
                UserDecisionDispatchError::Decision(UserDecisionError::InvalidRequest) => (
                    ErrorCode::InvalidArgument,
                    "decision request must be bounded and offer at least one answer path",
                ),
                UserDecisionDispatchError::Decision(UserDecisionError::InvalidOption) => {
                    (ErrorCode::InvalidArgument, "decision option is not allowed")
                }
                UserDecisionDispatchError::Decision(UserDecisionError::FreeformNotAllowed) => (
                    ErrorCode::InvalidArgument,
                    "freeform decision answer is not allowed",
                ),
                UserDecisionDispatchError::Decision(UserDecisionError::Expired) => {
                    (ErrorCode::DeadlineExceeded, "decision has expired")
                }
                UserDecisionDispatchError::Decision(UserDecisionError::Terminal) => (
                    ErrorCode::RevisionConflict,
                    "decision is not pending or is outside this workspace",
                ),
                // Nothing was written, so retrying after the backlog clears is
                // safe and is the intended response.
                UserDecisionDispatchError::Decision(UserDecisionError::PendingLimitReached) => (
                    ErrorCode::ResourceExhausted,
                    "the unanswered decision backlog is full for this workspace or daemon; \
                     answer some before asking another",
                ),
                UserDecisionDispatchError::Decision(UserDecisionError::CapacityReached) => (
                    ErrorCode::ResourceExhausted,
                    "the user decision store is full of pending or undelivered records; \
                     complete some before retrying",
                ),
            };
            ProtocolError::new(code, message)
        })?;
        Ok(value)
    });
    match response {
        Ok(value) => envelope(hello, request_id, ResponseOutcome::Ok, value),
        Err(error) => envelope(
            hello,
            request_id,
            ResponseOutcome::Error(error),
            serde_json::json!(null),
        ),
    }
}

#[coverage(off)] // coverage: reason=composition owner=daemon expires=2027-01-31 tests=production_dispatch_uses_the_trusted_root_before_and_after_session_creation
pub(super) fn dispatch_dispatch(
    agent: &SharedAgentRuntime,
    bound: &ConnectionWorkspace,
    request_id: usagi_core::infrastructure::ipc::RequestId,
    request: DaemonRequest,
    hello: &usagi_core::infrastructure::ipc::ServerHello,
    launch_client: &AgentLaunchClient,
) -> usagi_core::infrastructure::ipc::Envelope {
    use usagi_core::infrastructure::ipc::DaemonRequest;
    use usagi_core::infrastructure::ipc::{ErrorCode, ProtocolError, ResponseOutcome};
    let Some((operation_id, intent)) = (match request {
        DaemonRequest::Dispatch {
            operation_id,
            intent,
        } => Some((operation_id, intent)),
        _ => None,
    }) else {
        return usagi_daemon::presentation::ipc::reject_unhandled_request(
            request_id,
            serde_json::Value::Null,
            hello,
        );
    };
    let session_id = (|| {
        let snapshot = bound
            .sessions()
            .lock()
            .map_err(|_| {
                ProtocolError::new(ErrorCode::Unavailable, "session runtime is unavailable")
            })?
            .snapshot()
            .map_err(|_| {
                ProtocolError::new(
                    ErrorCode::Unavailable,
                    "daemon could not read managed sessions",
                )
            })?;
        if let Some(id) = session_id_by_name(&snapshot, &intent.session_name) {
            return Ok(id);
        }
        let created = perform_create(
            bound.sessions(),
            &SystemGit,
            &operation_id,
            &serde_json::json!({"name": intent.session_name}),
        )
        .map_err(|error| ProtocolError::new(ErrorCode::InvalidArgument, error.safe_message()))?;
        session_id_by_name(&created.body, &intent.session_name).ok_or_else(|| {
            ProtocolError::new(ErrorCode::Unavailable, "created session is not available")
        })
    })();
    let result = session_id.and_then(|session_id| {
        let scope = bound.scope_resolver();
        dispatch_agent_after_preflight(
            agent,
            &operation_id,
            &intent,
            session_id,
            &scope,
            None,
            launch_context(
                AgentLaunchSource::Unknown,
                AgentLaunchEntry::LegacyDispatch,
                Some(launch_client),
                None,
                None,
            ),
        )
    });
    match result {
        Ok(admission) => envelope(
            hello,
            request_id,
            ResponseOutcome::Accepted {
                operation_id: usagi_core::infrastructure::ipc::OperationId(
                    admission.operation_id.clone(),
                ),
                operation_revision: admission.revision,
            },
            serde_json::json!({"run_id": admission.operation_id, "terminal": admission.terminal, "completed": admission.completed}),
        ),
        Err(error) => envelope(
            hello,
            request_id,
            ResponseOutcome::Error(error),
            serde_json::json!(null),
        ),
    }
}

pub(super) fn session_id_by_name(snapshot: &serde_json::Value, name: &str) -> Option<SessionId> {
    session_lineage_by_name(snapshot, name).map(|(session_id, _)| session_id)
}

pub(super) fn session_lineage_by_name(
    snapshot: &serde_json::Value,
    name: &str,
) -> Option<(SessionId, Option<SessionId>)> {
    let session = snapshot
        .get("sessions")?
        .as_array()?
        .iter()
        .find(|session| {
            session.get("name").and_then(serde_json::Value::as_str) == Some(name)
                && session.get("lifecycle").and_then(serde_json::Value::as_str) == Some("available")
        })?;
    let session_id = serde_json::from_value(session.get("session_id")?.clone()).ok()?;
    let parent_session_id = session
        .get("parent_session_id")
        .filter(|parent| !parent.is_null())
        .cloned()
        .map(serde_json::from_value)
        .transpose()
        .ok()?;
    Some((session_id, parent_session_id))
}

#[coverage(off)] // coverage: reason=composition owner=daemon expires=2027-01-31 tests=production_agent_session_tools_only_reach_sessions_created_by_the_caller
pub(super) fn record_session_lineage(
    agent: &SharedAgentRuntime,
    workspace_id: WorkspaceId,
    snapshot: &serde_json::Value,
    name: &str,
) -> Result<SessionId, SessionRuntimeError> {
    let (session_id, parent_session_id) =
        session_lineage_by_name(snapshot, name).ok_or(SessionRuntimeError::Storage)?;
    agent
        .lock()
        .map_err(|_| SessionRuntimeError::Storage)?
        .dispatch_store()
        .record_session_parent(workspace_id, session_id, parent_session_id)
        .map_err(|_| SessionRuntimeError::Storage)?;
    Ok(session_id)
}

#[coverage(off)]
// coverage: reason=composition owner=daemon expires=2027-01-31 tests=explicit_artifact_replacement_runs_under_one_coalesced_operation
#[allow(clippy::too_many_lines)] // One guarded stop, handoff, and pre-commit recovery transaction.
#[allow(clippy::too_many_arguments)] // The draining tenant and PTY owners release fences only after the shared handoff barrier commits.
pub(super) fn dispatch_rollover(
    data_dir: &Path,
    fence: &GenerationFence,
    agent: &SharedAgentRuntime,
    bound: &ConnectionWorkspace,
    tenants: &super::TenantRegistry<super::FileWorkspaceFences, super::SystemTenantOpener>,
    terminal: &SharedTerminalRuntime,
    request_id: usagi_core::infrastructure::ipc::RequestId,
    request: DaemonRequest,
    hello: &usagi_core::infrastructure::ipc::ServerHello,
) -> usagi_core::infrastructure::ipc::Envelope {
    use usagi_core::infrastructure::ipc::{ErrorCode, ProtocolError, ResponseOutcome};

    let request = match request {
        DaemonRequest::Rollover {
            operation_id,
            restart_agents,
        } => Some((OperationId(operation_id), restart_agents)),
        _ => None,
    };
    let Some((operation, restart_agents)) = request else {
        return usagi_daemon::presentation::ipc::reject_unhandled_request(
            request_id,
            serde_json::Value::Null,
            hello,
        );
    };
    let registry = match GenerationRegistryFile::new(data_dir) {
        Ok(file) => GenerationRegistry::new(file, DEFAULT_GENERATION_LIMIT),
        Err(error) => {
            return envelope(
                hello,
                request_id,
                ResponseOutcome::Error(ProtocolError::new(ErrorCode::Busy, error.to_string())),
                serde_json::Value::Null,
            );
        }
    };
    let mut pending_restart = None;
    let result = rollover_trigger::execute_with_guard(
        &registry,
        &CurrentLocatorFile::new(data_dir),
        &fence.gate,
        &fence.ledger,
        &UnixStandbyProbe {
            data_dir,
            build: current_build(),
        },
        &operation,
        &mut || {
            match super::read_pending_daemon_agent_restart(data_dir) {
                Ok(None) => {}
                recovery => {
                    let reason = recovery.map_or_else(
                        |error| format!("could not read Agent restart recovery: {error}"),
                        |_| "an earlier daemon Agent restart is still recovering; no Agent was stopped".to_owned(),
                    );
                    return Err(
                        usagi_daemon::usecase::authority::routing::RolloverRefusal::AgentRestartRefused { reason },
                    );
                }
            }
            let mut agent = agent.lock().map_err(|_| {
                usagi_daemon::usecase::authority::routing::RolloverRefusal::McpAuthorityUnavailable
            })?;
            if let Some(restart) = &restart_agents {
                let planned = agent
                    .plan_daemon_restart_agents(&restart.expected, restart.force)
                    .map_err(|error| {
                        usagi_daemon::usecase::authority::routing::RolloverRefusal::AgentRestartRefused {
                            reason: error.message,
                        }
                    })?;
                let all_workspaces_adopted = planned.agents.iter().all(|item| {
                    bound
                        .workspaces
                        .workspace(item.runtime.terminal.workspace_id)
                        .is_some()
                });
                let workspace_root = planned
                    .agents
                    .first()
                    .and_then(|item| {
                        bound
                            .workspaces
                            .workspace(item.runtime.terminal.workspace_id)
                    })
                    .map(|tenant| tenant.root().to_path_buf());
                if !planned.agents.is_empty()
                    && (!all_workspaces_adopted || workspace_root.is_none())
                {
                    return Err(
                        usagi_daemon::usecase::authority::routing::RolloverRefusal::AgentRestartRefused {
                            reason: "live Agent workspace is no longer adopted; no Agent was stopped"
                                .to_owned(),
                        },
                    );
                }
                if let Some(workspace_root) = workspace_root {
                    let pending = PendingDaemonAgentRestart::new(
                        &operation,
                        fence.gate.generation(),
                        workspace_root,
                        &planned,
                    );
                    // Persist before the first signal. A process crash can now
                    // leave extra still-live entries, never an unrecorded
                    // stopped source; recovery skips those exact live entries.
                    write_pending_daemon_agent_restart(data_dir, &pending).map_err(|error| {
                        usagi_daemon::usecase::authority::routing::RolloverRefusal::AgentRestartRefused {
                            reason: format!("could not persist Agent restart recovery: {error}"),
                        }
                    })?;
                    // A failed stage stopped no source and grants no rollback
                    // authority, even if a selected Agent exits naturally.
                    pending_restart = Some(pending);
                }
                match agent.interrupt_agents_for_daemon_restart(
                    &restart.expected,
                    &restart.runtimes,
                    restart.force,
                ) {
                    Ok(_) => {}
                    Err(failure) => {
                        return Err(
                            usagi_daemon::usecase::authority::routing::RolloverRefusal::AgentRestartRefused {
                                reason: failure.error.message,
                            },
                        );
                    }
                }
            }
            let credentials = agent.provisioned_mcp_callers();
            if credentials == 0 {
                Ok(())
            } else {
                Err(
                    usagi_daemon::usecase::authority::routing::RolloverRefusal::McpAuthorityRetained {
                        credentials,
                        restart_requested: restart_agents.is_some(),
                    },
                )
            }
        },
    );
    let activity = super::DaemonWorkspaceActivity {
        terminal: Arc::clone(terminal),
        agent: Arc::clone(agent),
    };
    for root in tenants.release_draining(&fence.gate, &activity) {
        ErrorLog::record(&format!(
            "replaced daemon released workspace {}",
            root.display()
        ));
    }
    if (result.is_err() || !fence.gate.handed_off())
        && let Some(pending) = &pending_restart
    {
        // A failed or W1-aborted call may have written W1. Resolve that durable
        // boundary before minting old-owner credentials: if recovery rolls
        // forward, the successor owns the transaction; if it aborts, this owner
        // may resume.
        if registry.load().is_ok_and(|snapshot| {
            snapshot
                .document()
                .handoff
                .as_ref()
                .is_some_and(|handoff| handoff.operation == operation)
        }) {
            let _ = recover_rollover(
                &registry,
                &CurrentLocatorFile::new(data_dir),
                &mut observe_generation_process,
            );
        }
        let old_still_active = registry.load().is_ok_and(|snapshot| {
            snapshot.document().current == Some(fence.gate.generation())
                && !snapshot
                    .document()
                    .handoff
                    .as_ref()
                    .is_some_and(|handoff| handoff.operation == operation)
        });
        if old_still_active
            && let Ok(_recovery_lease) = fence
                .gate
                .acquire(usagi_daemon::usecase::authority::admission::LeaseClass::ActiveControl)
        {
            // Rollback also produces control effects after the failed handoff
            // reopened admission. Keep a later handoff behind every resumed
            // child, progress write, and completion cleanup.
            // The old owner performed the stop, so it also owns effect-zero
            // recovery if the handoff failed before W2. The durable transaction and
            // its background worker are the second safety net when this request or
            // its client disappears.
            let mut rollback = pending.clone();
            let all_adopted = rollback
                .agents
                .iter()
                .filter(|item| !item.completed)
                .all(|item| {
                    bound
                        .workspaces
                        .workspace(item.agent.target.workspace_id)
                        .is_some()
                });
            let restored = if all_adopted {
                restore_pending_daemon_agents(
                    data_dir,
                    agent,
                    &bound.scope_resolver(),
                    &mut rollback,
                    false,
                )
            } else {
                Err(std::io::Error::other("Agent workspace is unavailable"))
            };
            if let Err(error) = restored {
                ErrorLog::record(&format!(
                    "daemon rollover pre-commit Agent rollback failed: {error}"
                ));
            } else if rollback.agents.iter().all(|item| item.completed)
                && let Err(error) =
                    clear_pending_daemon_agent_restart(data_dir, &pending.operation_id)
            {
                ErrorLog::record(&format!(
                    "daemon rollover Agent rollback marker cleanup deferred: {error}"
                ));
            }
        } else {
            // The active worker retries after admission reopens, or the
            // successor owns recovery after a committed handoff.
        }
    }
    let result = match result {
        Ok(outcome) if !fence.gate.handed_off() => {
            let still_active = match registry.load() {
                Ok(snapshot) => snapshot.document().current == Some(fence.gate.generation()),
                Err(_) => true,
            };
            if still_active {
                Err("rollover did not commit authority; current daemon remains active".to_owned())
            } else {
                Ok(outcome)
            }
        }
        Ok(outcome) => Ok(outcome),
        Err(error) => Err(error.to_string()),
    };
    match result {
        Ok(outcome) => envelope(
            hello,
            request_id,
            ResponseOutcome::Accepted {
                operation_id: operation,
                operation_revision: 1,
            },
            serde_json::json!({"outcome": format!("{outcome:?}")}),
        ),
        Err(message) => envelope(
            hello,
            request_id,
            ResponseOutcome::Error(ProtocolError::new(ErrorCode::Busy, message)),
            serde_json::Value::Null,
        ),
    }
}

#[coverage(off)] // coverage: reason=composition owner=daemon expires=2027-01-31 tests=metrics_snapshot_is_served_through_the_daemon_endpoint
pub(super) fn dispatch_metrics(
    metrics: &SharedMetricsBroker,
    process_metrics: &SharedProcessResourceSampler,
    pipeline_metrics: &TerminalPipelineMetrics,
    observer: &mut Option<MetricsObserver>,
    request_id: usagi_core::infrastructure::ipc::RequestId,
    request: &DaemonRequest,
    hello: &usagi_core::infrastructure::ipc::ServerHello,
) -> usagi_core::infrastructure::ipc::Envelope {
    use usagi_core::infrastructure::ipc::{DaemonRequest, MetricsAction};
    use usagi_core::infrastructure::ipc::{ErrorCode, ProtocolError, ResponseOutcome};

    let action = match request {
        DaemonRequest::Metrics { action } => Some(action),
        _ => None,
    };
    let Some(action) = action else {
        return usagi_daemon::presentation::ipc::reject_unhandled_request(
            request_id,
            serde_json::Value::Null,
            hello,
        );
    };
    let snapshot = (|| {
        let mut broker = metrics
            .lock()
            .map_err(|_| ProtocolError::new(ErrorCode::Unavailable, "metrics are unavailable"))?;
        match action {
            MetricsAction::Subscribe => {
                if observer.is_none() {
                    *observer = Some(broker.subscribe());
                }
                Ok(broker.snapshot())
            }
            MetricsAction::Unsubscribe => {
                if let Some(current) = observer.take() {
                    broker.unsubscribe(current.subscription());
                }
                Ok(broker.snapshot())
            }
            MetricsAction::Snapshot => {
                let (cpu_percent_hundredths, resident_memory_bytes) = process_metrics
                    .lock()
                    .map_err(|_| {
                        ProtocolError::new(
                            ErrorCode::Unavailable,
                            "process metrics are unavailable",
                        )
                    })?
                    .snapshot();
                let retention = output_pipeline_counters();
                let projection_counters = pr_projection_counters();
                let sampled_at_ms = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |duration| {
                        u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
                    });
                Ok(broker.publish(MetricsSample {
                    sampled_at_ms,
                    cpu_percent_hundredths,
                    resident_memory_bytes,
                    terminal_dropped_bytes: retention.dropped_bytes,
                    terminal_coalesced_bytes: retention.coalesced_bytes,
                    terminal_backpressured_bytes: pipeline_metrics
                        .backpressured_bytes
                        .load(Ordering::Relaxed),
                    pr_projection_dropped_bytes: projection_counters.dropped_bytes,
                    pr_projection_coalesced_bytes: projection_counters.coalesced_bytes,
                    pr_projection_gaps: projection_counters.gaps,
                }))
            }
        }
    })();
    match snapshot {
        Ok(snapshot) => envelope(
            hello,
            request_id,
            ResponseOutcome::Ok,
            serde_json::json!(snapshot),
        ),
        Err(error) => envelope(
            hello,
            request_id,
            ResponseOutcome::Error(error),
            serde_json::Value::Null,
        ),
    }
}

pub(super) struct SessionDispatchContext<'a> {
    pub(super) bound: &'a ConnectionWorkspace,
    pub(super) teardown: &'a TeardownSignal,
    pub(super) agent: &'a SharedAgentRuntime,
    pub(super) terminal: &'a SharedTerminalRuntime,
    pub(super) cache_jobs: &'a usagi_daemon::usecase::session_cache_jobs::CacheJobs,
    pub(super) pr_inventory: &'a SharedPrInventory,
    pub(super) launch_client: Option<&'a AgentLaunchClient>,
}

#[coverage(off)] // coverage: reason=composition owner=daemon expires=2027-01-31 tests=production_session_create_reaches_daemon_and_durable_lifecycle
pub(super) fn dispatch_session(
    context: &SessionDispatchContext<'_>,
    request_id: usagi_core::infrastructure::ipc::RequestId,
    request: DaemonRequest,
    hello: &usagi_core::infrastructure::ipc::ServerHello,
) -> usagi_core::infrastructure::ipc::Envelope {
    use usagi_core::infrastructure::ipc::DaemonRequest;
    let request = match request {
        DaemonRequest::Session {
            action,
            operation_id,
            payload,
        } => Some((action, operation_id, payload)),
        _ => None,
    };
    let Some((action, operation_id, payload)) = request else {
        return usagi_daemon::presentation::ipc::reject_unhandled_request(
            request_id,
            serde_json::Value::Null,
            hello,
        );
    };
    let result = dispatch_session_action(context, action, &operation_id, &payload);
    session_response_envelope(action, result, request_id, hello)
}

pub(super) fn request_mcp_credential(body: &serde_json::Value) -> Option<&str> {
    match body.get("kind").and_then(serde_json::Value::as_str) {
        Some("session") => body
            .get("payload")
            .and_then(|payload| payload.get("_caller_credential"))
            .and_then(serde_json::Value::as_str),
        Some("agent_inventory" | "resume_agent" | "resume_agent_headless" | "dispatch_tool") => {
            body.get("caller_context")
                .and_then(|context| context.get("credential"))
                .and_then(serde_json::Value::as_str)
        }
        _ => None,
    }
}

pub(super) fn mcp_claim_response_body(
    credential: &str,
    store_root: &Path,
    memory_root: Option<&Path>,
    is_root: bool,
) -> serde_json::Value {
    let mut body = serde_json::json!({
        "credential": credential,
        "store_root": paths::wire_workspace_root(store_root),
        "is_root": is_root,
    });
    if let Some(memory_root) = memory_root {
        body["memory_root"] = serde_json::Value::String(paths::wire_workspace_root(memory_root));
    }
    body
}

#[coverage(off)]
// coverage: reason=composition owner=daemon expires=2027-01-31 tests=production_hook_capture_works_without_an_inherited_credential
#[allow(clippy::too_many_arguments)] // Claim binds workspace roots, exact peer identity, and the admitted transport in one response.
pub(super) fn dispatch_mcp_child_claim(
    agent: &SharedAgentRuntime,
    bound: &ConnectionWorkspace,
    data_dir: &Path,
    peer_process: &PeerProcess,
    connection: ConnectionId,
    request_id: usagi_core::infrastructure::ipc::RequestId,
    request: &DaemonRequest,
    hello: &usagi_core::infrastructure::ipc::ServerHello,
) -> usagi_core::infrastructure::ipc::Envelope {
    use usagi_core::infrastructure::ipc::DaemonRequest;
    use usagi_core::infrastructure::ipc::{ErrorCode, ProtocolError, ResponseOutcome};

    let unavailable = |message| ProtocolError::new(ErrorCode::Unavailable, message);
    let result = (|| {
        if !matches!(request, DaemonRequest::McpChildClaim) {
            return Err(ProtocolError::new(
                ErrorCode::InvalidArgument,
                "invalid MCP child claim",
            ));
        }
        let (credential, session_id, caller_workspace_id) = {
            let mut runtime = agent
                .lock()
                .map_err(|_| unavailable("agent owner is unavailable"))?;
            if peer_process.ancestors.is_empty() {
                return Err(ProtocolError::new(
                    ErrorCode::OwnershipUnknown,
                    "MCP child process lineage is unavailable",
                ));
            }
            let peer_start_identity =
                peer_process
                    .process_start_identity
                    .as_deref()
                    .ok_or_else(|| {
                        ProtocolError::new(
                            ErrorCode::OwnershipUnknown,
                            "MCP child process identity is unavailable",
                        )
                    })?;
            let credential = runtime.claim_mcp_child_with_ancestors(
                peer_process.pid,
                peer_start_identity,
                &peer_process.ancestors,
                connection,
                &|pid, expected_identity| match process_start_identity(pid) {
                    Ok(actual_identity) => actual_identity == expected_identity,
                    Err(error) => error.kind() != std::io::ErrorKind::NotFound,
                },
            )?;
            let session_id = runtime.caller_session(&credential);
            let caller_workspace_id = runtime
                .mcp_caller_workspace(&credential)
                .ok_or_else(|| unavailable("claimed MCP caller workspace is unavailable"))?;
            (credential, session_id, caller_workspace_id)
        };
        if caller_workspace_id != bound.tenant.workspace_id() {
            return Err(ProtocolError::new(
                ErrorCode::PermissionDenied,
                "MCP child workspace does not match claimed Agent runtime",
            ));
        }
        let claimed_tenant = bound
            .workspaces
            .workspace(caller_workspace_id)
            .ok_or_else(|| unavailable("claimed Agent workspace is unavailable"))?;
        // Always load MCP policy from the claimed Agent's canonical workspace
        // root (read-only to agents), never from a client-chosen workspace or
        // an agent-writable session worktree.
        let store_root = claimed_tenant.root().to_path_buf();
        let memory_enabled =
            super::agent_provisioning::configured_mcp_tools(data_dir, claimed_tenant.root())
                .map_err(|()| unavailable("agent memory settings are unavailable"))?
                .families
                .memory;
        let memory_root = if memory_enabled {
            let root = data_dir
                .join("agent-memory")
                .join(claimed_tenant.workspace_id().to_string())
                .canonicalize()
                .map_err(|_| unavailable("agent memory store is unavailable"))?;
            validate_owned_directory(&root)
                .map_err(|_| unavailable("agent memory store is unavailable"))?;
            Some(root)
        } else {
            None
        };
        Ok((credential, store_root, memory_root, session_id.is_none()))
    })();
    match result {
        Ok((credential, store_root, memory_root, is_root)) => envelope(
            hello,
            request_id,
            ResponseOutcome::Ok,
            mcp_claim_response_body(&credential, &store_root, memory_root.as_deref(), is_root),
        ),
        Err(error) => envelope(
            hello,
            request_id,
            ResponseOutcome::Error(error),
            serde_json::Value::Null,
        ),
    }
}

pub(super) fn session_response_envelope(
    action: usagi_core::infrastructure::ipc::SessionAction,
    result: Result<usagi_daemon::usecase::session_runtime::SessionReply, SessionRuntimeError>,
    request_id: usagi_core::infrastructure::ipc::RequestId,
    hello: &usagi_core::infrastructure::ipc::ServerHello,
) -> usagi_core::infrastructure::ipc::Envelope {
    use usagi_core::infrastructure::ipc::ResponseOutcome;
    use usagi_core::infrastructure::ipc::SessionAction;
    match result {
        Ok(reply) => {
            let outcome = if matches!(action, SessionAction::Create | SessionAction::Remove) {
                ResponseOutcome::Accepted {
                    operation_id: usagi_core::infrastructure::ipc::OperationId(
                        reply.operation_id.clone(),
                    ),
                    operation_revision: reply.revision,
                }
            } else {
                ResponseOutcome::Ok
            };
            // A mutation is synchronously finalized by the lifecycle runtime,
            // but its wire outcome remains Accepted so retries retain the
            // producer-issued operation identity.  Carry the safe final hook
            // beside the snapshot: interactive clients use it to retire their
            // pending UI only after the matching daemon operation completed.
            let mut body = reply.body;
            if let Some(kind) = match action {
                SessionAction::Create => Some("session.created"),
                SessionAction::Remove => Some("session.removed"),
                SessionAction::Clean
                | SessionAction::Cache
                | SessionAction::Sleep
                | SessionAction::KeepAlive
                | SessionAction::Agents
                | SessionAction::List
                | SessionAction::Status
                | SessionAction::Overview
                | SessionAction::Prompt
                | SessionAction::Complete
                | SessionAction::Pr
                | SessionAction::NoteGet
                | SessionAction::NoteUpdate
                | SessionAction::TodoList
                | SessionAction::TodoAdd
                | SessionAction::TodoUpdate
                | SessionAction::TodoRemove
                | SessionAction::DecisionList
                | SessionAction::DecisionLog
                | SessionAction::DelegateBrief => None,
            } && let Some(object) = body.as_object_mut()
            {
                object.insert(
                    "hook".to_owned(),
                    serde_json::json!({
                        "kind": kind,
                        "operation_id": reply.operation_id,
                        "revision": reply.revision,
                    }),
                );
            }
            envelope(hello, request_id, outcome, body)
        }
        // A delegation answers with its own structured outcome: the caller has to
        // be able to tell a clean rejection from a session that is still there
        // because its worker's fate is unknown, and a code and a sentence cannot
        // carry that.
        Err(SessionRuntimeError::Delegation(failure)) => {
            let mut error =
                usagi_core::infrastructure::ipc::ProtocolError::new(failure.code, &failure.message);
            error.side_effect = if failure.reconcile.left_side_effect() {
                usagi_core::infrastructure::ipc::SideEffect::PartialOrUnknown
            } else {
                usagi_core::infrastructure::ipc::SideEffect::None
            };
            error.details = Some(failure.details());
            envelope(
                hello,
                request_id,
                ResponseOutcome::Error(error),
                serde_json::json!(null),
            )
        }
        Err(error) => {
            let code = match &error {
                SessionRuntimeError::IdempotencyConflict => {
                    usagi_core::infrastructure::ipc::ErrorCode::IdempotencyConflict
                }
                SessionRuntimeError::AgentFailure { code, .. } => *code,
                SessionRuntimeError::Delivery(_) => {
                    usagi_core::infrastructure::ipc::ErrorCode::Unavailable
                }
                SessionRuntimeError::PermissionDenied => {
                    usagi_core::infrastructure::ipc::ErrorCode::PermissionDenied
                }
                _ => usagi_core::infrastructure::ipc::ErrorCode::InvalidArgument,
            };
            envelope(
                hello,
                request_id,
                ResponseOutcome::Error(usagi_core::infrastructure::ipc::ProtocolError::new(
                    code,
                    error.safe_message(),
                )),
                serde_json::json!(null),
            )
        }
    }
}

pub(super) fn exact_merged_pr_head(
    inventory: Option<usagi_core::infrastructure::ipc::PrSnapshot>,
    branch_head: Option<String>,
) -> Option<String> {
    use usagi_core::domain::session_lifecycle::{join_merged_heads, merged_heads};

    let inventory = inventory?;
    let head = branch_head?;
    // A Multi-Repo session reports one branch head per repository. Each is
    // proven on its own, so an unmerged repository keeps Git's safe deletion.
    join_merged_heads(merged_heads(&head).filter(|oid| {
        inventory.entries.iter().any(|entry| {
            entry.state == usagi_core::domain::pr_inventory::PrState::Merged
                && entry.head_oid.as_deref() == Some(*oid)
        })
    }))
}

pub(super) fn best_effort_merged_pr_head(
    inventory: &SharedPrInventory,
    session_id: SessionId,
    branch_head: Option<String>,
) -> Option<String> {
    // PR state is optional evidence for squash-merge branch deletion. If its
    // independent projection is unavailable, retain Git's safe `branch -d`
    // behavior instead of blocking worktree removal.
    let snapshot = inventory
        .lock()
        .ok()
        .and_then(|mut inventory| inventory.snapshot(session_id).ok());
    exact_merged_pr_head(snapshot, branch_head)
}

/// Reconcile the daemon-owned lifecycle set with Git's managed namespace.
///
/// This runs inside the daemon that already owns the workspace fence. Every
/// deletion re-reads lifecycle state immediately before touching Git, so a
/// resource that became linked after inventory cannot be removed.
#[coverage(off)]
// coverage: reason=composition owner=daemon expires=2027-01-31 tests=running_daemon_cleans_a_merged_orphan_branch_without_touching_active_sessions
#[allow(clippy::too_many_lines)] // 1 つの決定表を分けると読み手が追う状態が増えるため、この関数はまとめて置く。
pub(super) fn clean_orphan_session_resources(
    bound: &ConnectionWorkspace,
    agent: Option<&SharedAgentRuntime>,
    apply: bool,
    force: bool,
    target: Option<&usagi_core::usecase::clean::CleanTarget>,
) -> Result<serde_json::Value, SessionRuntimeError> {
    use usagi_core::infrastructure::git::{
        delete_branch, related_workspace_lifecycles, remove_orphan_worktree,
    };
    use usagi_core::usecase::clean::{
        CleanCandidate, CleanInventory, DaemonWorkspaceData, ReportedOnce, claimed_elsewhere,
        describe_withheld, plan_with_withheld,
    };

    /// What the untargeted apply pass last logged as withheld, per workspace.
    /// The pass repeats every few minutes; an unchanged condition is logged once.
    static WITHHELD: std::sync::Mutex<ReportedOnce> = std::sync::Mutex::new(ReportedOnce::new());

    let lifecycle = || -> Result<(PathBuf, BTreeSet<String>), SessionRuntimeError> {
        let sessions = bound
            .sessions()
            .lock()
            .map_err(|_| SessionRuntimeError::Storage)?;
        let root = sessions.repository_root().to_path_buf();
        let snapshot = sessions
            .snapshot()
            .map_err(|_| SessionRuntimeError::Storage)?;
        let items = snapshot
            .get("sessions")
            .and_then(serde_json::Value::as_array)
            .ok_or(SessionRuntimeError::Storage)?;
        let names = items
            .iter()
            .map(|item| {
                item.get("name")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned)
                    .ok_or(SessionRuntimeError::Storage)
            })
            .collect::<Result<_, _>>()?;
        Ok((root, names))
    };
    let (root, names) = lifecycle()?;
    // A workspace root that is not a repository mirrors the ones it contains.
    // Observe the same repositories teardown deletes the session branch in, so a
    // branch an earlier teardown left behind in one of them is found here.
    let repositories = usagi_core::infrastructure::git::observe_workspace(&SystemGit, &root)
        .map_err(|error| {
            SessionRuntimeError::DurableFailure(format!(
                "could not inspect orphan session resources: {error}"
            ))
        })?;
    // A repository can be shared with another workspace — a mirror workspace and
    // a workspace opened on one of its repositories — whose sessions keep their
    // branches in it too. Their lifecycles are read from the state subtrees
    // beside this workspace's own, so the protection does not depend on this
    // daemon holding them.
    let related = || {
        related_workspace_lifecycles(&SystemGit, bound.tenant.state_dir(), &root).map_err(|error| {
            SessionRuntimeError::DurableFailure(format!(
                "could not inspect orphan session resources: {error}"
            ))
        })
    };
    let mut daemon_data = related()?;
    daemon_data.push(DaemonWorkspaceData {
        root: root.clone(),
        dir: PathBuf::new(),
        root_exists: true,
        sessions: Some(names),
        unreadable: false,
    });
    let planned = plan_with_withheld(&CleanInventory {
        daemon_data,
        repositories,
        ..CleanInventory::default()
    });
    // Withheld branches are part of every reply. Only the untargeted apply pass
    // logs them: a targeted request is one step of a CLI run that prints them
    // itself, and a dry run changes nothing.
    let withheld = describe_withheld(&planned.withheld);
    if apply && target.is_none() {
        let changed = match WITHHELD.lock() {
            Ok(mut reported) => reported.changed(&root, withheld.clone()),
            Err(_) => withheld.clone(),
        };
        for line in &changed {
            ErrorLog::record(line);
        }
    }
    let git_candidates = planned
        .candidates
        .into_iter()
        .filter(|candidate| target.is_none_or(|target| target.matches(candidate)))
        .filter(|candidate| {
            matches!(
                candidate,
                CleanCandidate::Worktree { .. } | CleanCandidate::Branch { .. }
            )
        })
        .collect::<Vec<_>>();
    if target.is_some() && git_candidates.len() != 1 {
        return Err(SessionRuntimeError::DurableFailure(
            "selected resource is no longer an orphan cleanup candidate".into(),
        ));
    }
    let agent = agent.filter(|_| target.is_none());
    let failed_reservations = agent.map_or_else(
        || Ok(Vec::new()),
        |agent| {
            agent
                .lock()
                .map_err(|_| SessionRuntimeError::Storage)?
                .failed_reservation_ids()
                .map_err(|_| SessionRuntimeError::Storage)
        },
    )?;
    let mut described = git_candidates
        .iter()
        .map(|candidate| match candidate {
            CleanCandidate::Worktree {
                root,
                path,
                requires_force,
                ..
            } => serde_json::json!({
                "kind": "worktree",
                "name": candidate.session_name(),
                "path": path,
                "repository": root,
                "protected": requires_force,
            }),
            CleanCandidate::Branch {
                root,
                name,
                requires_force,
                ..
            } => serde_json::json!({
                "kind": "branch",
                "name": name,
                "repository": root,
                "protected": requires_force,
            }),
            _ => unreachable!(),
        })
        .collect::<Vec<_>>();
    described.extend(failed_reservations.iter().map(|runtime| {
        serde_json::json!({
            "kind": "agent_reservation",
            "name": runtime.as_str(),
            "protected": true,
        })
    }));
    if !apply {
        return Ok(serde_json::json!({
            "mode": "dry_run",
            "target": target,
            "candidates": described,
            "withheld": withheld,
            "removed": 0,
            "protected": git_candidates.iter().filter(|item| item.requires_force()).count()
                + failed_reservations.len(),
        }));
    }

    let mut removed = 0usize;
    let mut protected = 0usize;
    if !failed_reservations.is_empty() {
        if force {
            removed += agent
                .ok_or(SessionRuntimeError::InvalidRequest)?
                .lock()
                .map_err(|_| SessionRuntimeError::Storage)?
                .clean_failed_reservations()
                .map_err(|error| {
                    SessionRuntimeError::DurableFailure(format!(
                        "could not clean failed Agent reservations: {}",
                        error.message
                    ))
                })?;
        } else {
            protected += failed_reservations.len();
        }
    }
    for candidate in &git_candidates {
        if candidate.requires_force() && !force {
            protected += 1;
            continue;
        }
        let name = candidate
            .session_name()
            .ok_or(SessionRuntimeError::InvalidRequest)?;
        let (_, current) = lifecycle()?;
        if current.contains(name) {
            return Err(SessionRuntimeError::DurableFailure(format!(
                "orphan cleanup stopped because session \"{name}\" became active"
            )));
        }
        let result = match candidate {
            CleanCandidate::Worktree { root, path, .. } => {
                // A worktree nested in a mirrored session tree leaves the
                // session's artifacts where they are: nothing to archive.
                if candidate.removes_session_tree() {
                    usagi_core::infrastructure::artifacts::archive_before_removal(
                        path,
                        force,
                        &ErrorLog::record,
                    )
                    .map_err(anyhow::Error::from)
                } else {
                    Ok(())
                }
                // Git keeps a locked registration through a single `--force`.
                // Only a forced cleanup overrides it, as a forced teardown does.
                .and_then(|()| {
                    remove_orphan_worktree(&SystemGit, root, path, force, &ErrorLog::record)
                })
            }
            CleanCandidate::Branch {
                root: repository,
                name: branch,
                ..
            } => {
                let anchor = match usagi_core::infrastructure::git::repository_anchor(
                    &SystemGit, repository,
                ) {
                    Ok(anchor) => anchor,
                    Err(error) => {
                        return Err(SessionRuntimeError::DurableFailure(format!(
                            "could not inspect orphan session resources: {error}"
                        )));
                    }
                };
                if claimed_elsewhere(&related()?, &root, &anchor, name) {
                    return Err(SessionRuntimeError::DurableFailure(format!(
                        "orphan cleanup stopped because another workspace now registers \
                         branch \"{branch}\" or its lifecycle document can no longer be read"
                    )));
                }
                delete_branch(
                    &SystemGit,
                    repository,
                    branch,
                    candidate.requires_force() && force,
                )
            }
            _ => unreachable!(),
        };
        result.map_err(|error| {
            SessionRuntimeError::DurableFailure(format!(
                "could not clean orphan session resource \"{name}\": {error}"
            ))
        })?;
        removed += 1;
    }
    Ok(serde_json::json!({
        "mode": "apply",
        "target": target,
        "candidates": described,
        "withheld": withheld,
        "removed": removed,
        "protected": protected,
    }))
}

#[allow(clippy::too_many_lines)] // The signed-out launch fence must run under the same owner lock as admission.
#[coverage(off)]
// coverage: reason=composition owner=daemon expires=2027-01-31 tests=production_dispatch_uses_the_trusted_root_before_and_after_session_creation
fn admit_agent_dispatch_request(
    agent: &SharedAgentRuntime,
    scope: &dyn SessionScopeResolver,
    request: &AgentDispatchRequest,
    resume_caller: Option<&usagi_daemon::usecase::agent_ipc::AuthenticatedDispatchCaller>,
    launch_client: &AgentLaunchClient,
) -> Result<AgentAdmission, usagi_core::infrastructure::ipc::ProtocolError> {
    use usagi_core::infrastructure::ipc::{ErrorCode, ProtocolError};
    let preflight = agent
        .lock()
        .map_err(|_| ProtocolError::new(ErrorCode::Unavailable, "agent owner is unavailable"))
        .and_then(|owner| match request {
            AgentDispatchRequest::Launch(operation_id, intent) => {
                owner.prepare_launch_readiness(operation_id, intent)
            }
            AgentDispatchRequest::Resume(operation_id, target, prompt) => match prompt {
                Some(prompt) => {
                    owner.prepare_headless_resume_readiness(operation_id, target, prompt)
                }
                None => owner.prepare_resume_readiness(operation_id, target),
            },
            AgentDispatchRequest::RepairResume(operation_id, target, revision) => {
                owner.prepare_current_integration_resume_readiness(operation_id, target, *revision)
            }
            _ => unreachable!("maintenance was handled before readiness"),
        })?;
    // Only an Agent pane the user opens in the TUI may start a signed-out CLI so
    // the user can sign in inside it. Every resume can be driven by a script or
    // another Agent, so it keeps requiring a signed-in CLI.
    let policy = if matches!(request, AgentDispatchRequest::Launch(..)) {
        ReadinessPolicy::Interactive
    } else {
        ReadinessPolicy::Required
    };
    let readiness = run_agent_readiness(agent, preflight.as_ref(), policy)?;
    let workspace = match request {
        AgentDispatchRequest::Launch(_, intent) => intent.workspace,
        AgentDispatchRequest::Resume(_, target, _)
        | AgentDispatchRequest::RepairResume(_, target, _) => target.workspace_id,
        _ => unreachable!("maintenance was handled before readiness"),
    };
    let _environment = agent.prepare_environment(workspace, preflight.is_some())?;
    let (resume_source, resume_actor, resume_operation) = match resume_caller {
        Some(authenticated) => (
            AgentLaunchSource::Mcp,
            Some(&authenticated.caller),
            Some(authenticated.run_id),
        ),
        None => (AgentLaunchSource::Manual, None, None),
    };
    agent
        .lock()
        .map_err(|_| ProtocolError::new(ErrorCode::Unavailable, "agent owner is unavailable"))
        .and_then(|mut owner| match request {
            AgentDispatchRequest::Launch(operation_id, intent) => {
                // A prompt may have been queued while the probe ran outside the
                // lock; it must not be typed into a signed-out CLI's login screen.
                if readiness == AgentReadiness::SignedOut {
                    owner.refuse_queued_prompt_for_signed_out_launch(intent)?;
                }
                owner.launch_from_after_readiness(
                    operation_id,
                    intent,
                    scope,
                    preflight.as_ref(),
                    launch_context(
                        AgentLaunchSource::Manual,
                        AgentLaunchEntry::Agent,
                        Some(launch_client),
                        None,
                        None,
                    ),
                )
            }
            AgentDispatchRequest::Resume(operation_id, target, prompt) => {
                let context = launch_context(
                    resume_source,
                    AgentLaunchEntry::SessionResume,
                    Some(launch_client),
                    resume_actor,
                    resume_operation,
                );
                match prompt {
                    Some(prompt) => owner.resume_headless_from_after_readiness(
                        operation_id,
                        target,
                        prompt,
                        scope,
                        preflight.as_ref(),
                        context,
                    ),
                    None => owner.resume_from_after_readiness(
                        operation_id,
                        target,
                        scope,
                        preflight.as_ref(),
                        context,
                    ),
                }
            }
            AgentDispatchRequest::RepairResume(operation_id, target, revision) => owner
                .resume_with_current_integration_from_after_readiness(
                    operation_id,
                    target,
                    *revision,
                    scope,
                    preflight.as_ref(),
                    launch_context(
                        resume_source,
                        AgentLaunchEntry::IntegrationRepair,
                        Some(launch_client),
                        resume_actor,
                        resume_operation,
                    ),
                ),
            _ => unreachable!("maintenance was handled before readiness"),
        })
}

#[coverage(off)] // coverage: reason=composition owner=daemon expires=2027-01-31 tests=agent_ipc_e2e
fn dispatch_agent_maintenance(
    agent: &SharedAgentRuntime,
    request: &AgentDispatchRequest,
    visible_sessions: Option<&BTreeSet<SessionId>>,
) -> Option<Result<serde_json::Value, usagi_core::infrastructure::ipc::ProtocolError>> {
    use usagi_core::infrastructure::ipc::{ErrorCode, ProtocolError};

    match request {
        AgentDispatchRequest::Inventory(workspace) => Some(
            agent
                .lock()
                .map_err(|_| {
                    ProtocolError::new(ErrorCode::Unavailable, "agent owner is unavailable")
                })
                .map(|agent| {
                    let mut inventory = agent.inventory(*workspace);
                    if let Some(visible_sessions) = visible_sessions {
                        inventory.runtimes.retain(|item| {
                            item.runtime
                                .session_id
                                .is_some_and(|session| visible_sessions.contains(&session))
                        });
                        let runtime_ids = inventory
                            .runtimes
                            .iter()
                            .map(|item| item.runtime.agent_runtime_id)
                            .collect::<BTreeSet<_>>();
                        inventory
                            .resumable
                            .retain(|item| runtime_ids.contains(&item.runtime_id));
                    }
                    serde_json::to_value(inventory).expect("safe Agent inventory is serializable")
                }),
        ),
        AgentDispatchRequest::WorkspaceObservation(workspace) => Some(
            agent
                .lock()
                .map_err(|_| {
                    ProtocolError::new(ErrorCode::Unavailable, "agent owner is unavailable")
                })
                .and_then(|agent| agent.workspace_observation(*workspace))
                .map(|observation| {
                    serde_json::to_value(observation)
                        .expect("safe Agent workspace observation is serializable")
                }),
        ),
        AgentDispatchRequest::Diagnose(workspace, expected) => Some(
            agent
                .lock()
                .map_err(|_| {
                    ProtocolError::new(ErrorCode::Unavailable, "agent owner is unavailable")
                })
                .and_then(|agent| agent.diagnose_integrations(*workspace, expected))
                .map(|diagnosis| {
                    serde_json::to_value(diagnosis).expect("safe Agent diagnosis is serializable")
                }),
        ),
        AgentDispatchRequest::PlanRestart(expected, force) => Some(
            agent
                .lock()
                .map_err(|_| {
                    ProtocolError::new(ErrorCode::Unavailable, "agent owner is unavailable")
                })
                .and_then(|agent| agent.plan_daemon_restart_agents(expected, *force))
                .map(|plan| {
                    serde_json::to_value(plan).expect("safe Agent restart plan is serializable")
                }),
        ),
        AgentDispatchRequest::Restart(workspace, expected, runtimes, force) => Some(
            agent
                .lock()
                .map_err(|_| {
                    ProtocolError::new(ErrorCode::Unavailable, "agent owner is unavailable")
                })
                .and_then(|mut agent| {
                    let (interrupted, diagnosis) =
                        agent.interrupt_outdated_agents(*workspace, expected, runtimes, *force)?;
                    Ok(serde_json::json!({
                        "interrupted": interrupted,
                        "diagnosis": diagnosis,
                        "inventory": agent.inventory(*workspace)
                    }))
                }),
        ),
        AgentDispatchRequest::Launch(..)
        | AgentDispatchRequest::Resume(..)
        | AgentDispatchRequest::RepairResume(..) => None,
    }
}

#[allow(clippy::too_many_lines)] // One boundary keeps optional Agent authority and admission atomic.
#[coverage(off)] // coverage: reason=composition owner=daemon expires=2027-01-31 tests=agent_ipc_e2e
pub(super) fn dispatch_agent(
    agent: &SharedAgentRuntime,
    bound: &ConnectionWorkspace,
    request_id: usagi_core::infrastructure::ipc::RequestId,
    request: DaemonRequest,
    hello: &usagi_core::infrastructure::ipc::ServerHello,
    launch_client: &AgentLaunchClient,
) -> usagi_core::infrastructure::ipc::Envelope {
    use usagi_core::infrastructure::ipc::DaemonRequest;
    use usagi_core::infrastructure::ipc::ResponseOutcome;
    let request = match request {
        DaemonRequest::Agent {
            operation_id,
            intent,
        } => Some((AgentDispatchRequest::Launch(operation_id, intent), None)),
        DaemonRequest::AgentInventory {
            workspace,
            caller_context,
        } => Some((AgentDispatchRequest::Inventory(workspace), caller_context)),
        DaemonRequest::AgentWorkspaceObservation { workspace } => {
            Some((AgentDispatchRequest::WorkspaceObservation(workspace), None))
        }
        DaemonRequest::DiagnoseAgents {
            workspace,
            expected,
        } => Some((AgentDispatchRequest::Diagnose(workspace, expected), None)),
        DaemonRequest::PlanDaemonRestartAgents { expected, force } => {
            Some((AgentDispatchRequest::PlanRestart(expected, force), None))
        }
        DaemonRequest::RestartAgents {
            workspace,
            expected,
            runtimes,
            force,
        } => Some((
            AgentDispatchRequest::Restart(workspace, expected, runtimes, force),
            None,
        )),
        DaemonRequest::ResumeAgent {
            operation_id,
            target,
            caller_context,
        } => Some((
            AgentDispatchRequest::Resume(operation_id, target, None),
            caller_context,
        )),
        DaemonRequest::ResumeAgentHeadless {
            operation_id,
            target,
            prompt,
            caller_context,
        } => Some((
            AgentDispatchRequest::Resume(operation_id, target, Some(prompt)),
            caller_context,
        )),
        DaemonRequest::ResumeAgentWithCurrentIntegration {
            operation_id,
            target,
            expected_revision,
        } => Some((
            AgentDispatchRequest::RepairResume(operation_id, target, expected_revision),
            None,
        )),
        _ => None,
    };
    let Some((request, caller_context)) = request else {
        return usagi_daemon::presentation::ipc::reject_unhandled_request(
            request_id,
            serde_json::Value::Null,
            hello,
        );
    };
    let mut resume_caller = None;
    let ownership = caller_context.map(|caller_context| {
        use usagi_core::infrastructure::ipc::{ErrorCode, ProtocolError};

        let authenticated = agent
            .lock()
            .map_err(|_| ProtocolError::new(ErrorCode::Unavailable, "agent owner is unavailable"))?
            .mcp_dispatch_context(&caller_context.credential)
            .ok_or_else(|| {
                ProtocolError::new(
                    ErrorCode::OwnershipUnknown,
                    "agent caller provenance is unknown",
                )
            })?;
        let workspace = bound
            .sessions()
            .lock()
            .map_err(|_| {
                ProtocolError::new(ErrorCode::Unavailable, "session runtime is unavailable")
            })?
            .workspace_id()
            .map_err(|_| {
                ProtocolError::new(ErrorCode::Unavailable, "workspace identity is unavailable")
            })?;
        if authenticated.workspace_id != workspace {
            return Err(ProtocolError::new(
                ErrorCode::OwnershipUnknown,
                "agent caller does not belong to this workspace",
            ));
        }
        resume_caller = Some(authenticated.clone());
        let requested_workspace = match &request {
            AgentDispatchRequest::Inventory(requested) => *requested,
            AgentDispatchRequest::Resume(_, target, _) => target.workspace_id,
            _ => workspace,
        };
        if requested_workspace != workspace {
            return Err(ProtocolError::new(
                ErrorCode::OwnershipUnknown,
                "agent request does not belong to this workspace",
            ));
        }
        bound
            .sessions()
            .lock()
            .map_err(|_| {
                ProtocolError::new(ErrorCode::Unavailable, "session runtime is unavailable")
            })?
            .created_session_ids(&authenticated.caller)
            .map_err(|_| {
                ProtocolError::new(ErrorCode::Unavailable, "session ownership is unavailable")
            })
    });
    let ownership = match ownership.transpose() {
        Ok(ownership) => ownership,
        Err(error) => {
            return envelope(
                hello,
                request_id,
                ResponseOutcome::Error(error),
                serde_json::Value::Null,
            );
        }
    };
    if let (Some(owned), AgentDispatchRequest::Resume(_, target, _)) = (&ownership, &request)
        && target
            .session_id
            .is_none_or(|session| !owned.contains(&session))
    {
        return envelope(
            hello,
            request_id,
            ResponseOutcome::Error(usagi_core::infrastructure::ipc::ProtocolError::new(
                usagi_core::infrastructure::ipc::ErrorCode::PermissionDenied,
                "caller did not create the target session",
            )),
            serde_json::Value::Null,
        );
    }
    let scope = bound.scope_resolver();
    if let Some(result) = dispatch_agent_maintenance(agent, &request, ownership.as_ref()) {
        return match result {
            Ok(body) => envelope(hello, request_id, ResponseOutcome::Ok, body),
            Err(error) => envelope(
                hello,
                request_id,
                ResponseOutcome::Error(error),
                serde_json::Value::Null,
            ),
        };
    }
    // The first owner visit captures immutable facts, the provider command runs
    // after its guard is dropped, and the second visit repeats every fence.
    let result = admit_agent_dispatch_request(
        agent,
        &scope,
        &request,
        resume_caller.as_ref(),
        launch_client,
    );
    match result {
        Ok(admission) => {
            // `Ok` is the durable final — direct or replayed after a reconnect —
            // and `ResponseOutcome::Ok` carries no envelope operation identity, so
            // the body is what makes the final correlatable to the producer's
            // pending operation. Every answer therefore states its own
            // `operation_id` and the digest of the intent it was admitted for
            // (#522); the client refuses a final that does not match both.
            let outcome = if admission.completed {
                ResponseOutcome::Ok
            } else {
                ResponseOutcome::Accepted {
                    operation_id: usagi_core::infrastructure::ipc::OperationId(
                        admission.operation_id.clone(),
                    ),
                    operation_revision: admission.revision,
                }
            };
            let body = serde_json::json!({
                "operation_id": admission.operation_id,
                "semantic_digest": admission.semantic_digest,
                "terminal": admission.terminal,
                "continuation": admission.continuation,
                "resume_relation": admission.resume_relation,
                "completed": admission.completed,
            });
            envelope(hello, request_id, outcome, body)
        }
        Err(error) => envelope(
            hello,
            request_id,
            ResponseOutcome::Error(error),
            serde_json::json!(null),
        ),
    }
}

#[coverage(off)] // coverage: reason=real_io owner=daemon expires=2027-01-31 tests=production_dispatch_uses_the_trusted_root_before_and_after_session_creation
pub(super) fn run_agent_readiness(
    agent: &SharedAgentRuntime,
    preflight: Option<&AgentReadinessPreflight>,
    policy: ReadinessPolicy,
) -> Result<AgentReadiness, usagi_core::infrastructure::ipc::ProtocolError> {
    let Some(preflight) = preflight else {
        return Ok(AgentReadiness::Ready);
    };
    readiness_verdict(agent.readiness.observe(preflight.product()), policy)
}

#[coverage(off)] // coverage: reason=composition owner=daemon expires=2027-01-31 tests=production_dispatch_uses_the_trusted_root_before_and_after_session_creation
pub(super) fn dispatch_agent_after_preflight(
    agent: &SharedAgentRuntime,
    operation_id: &str,
    intent: &usagi_core::infrastructure::ipc::DispatchIntent,
    session: SessionId,
    scope: &dyn SessionScopeResolver,
    planned_worker: Option<&usagi_core::domain::agent::Agent>,
    context: AgentLaunchContext,
) -> Result<
    usagi_daemon::usecase::agent_ipc::AgentAdmission,
    usagi_core::infrastructure::ipc::ProtocolError,
> {
    use usagi_core::infrastructure::ipc::{ErrorCode, ProtocolError};
    let preflight = agent
        .lock()
        .map_err(|_| ProtocolError::new(ErrorCode::Unavailable, "agent owner is unavailable"))?
        .prepare_dispatch_readiness(operation_id, intent)?;
    // A dispatch always delivers its prompt at spawn, so the CLI must already be
    // signed in.
    run_agent_readiness(agent, preflight.as_ref(), ReadinessPolicy::Required)?;
    let _environment = agent.prepare_environment(intent.workspace, preflight.is_some())?;
    let mut agent = agent
        .lock()
        .map_err(|_| ProtocolError::new(ErrorCode::Unavailable, "agent owner is unavailable"))?;
    agent.dispatch_from_after_readiness(
        operation_id,
        intent,
        session,
        scope,
        preflight.as_ref(),
        planned_worker,
        context,
    )
}

#[coverage(off)] // coverage: reason=composition owner=daemon expires=2027-01-31 tests=production_hook_capture_works_without_an_inherited_credential
pub(super) fn dispatch_codex_session_capture(
    agent: &SharedAgentRuntime,
    peer_process: &PeerProcess,
    request_id: usagi_core::infrastructure::ipc::RequestId,
    request: DaemonRequest,
    hello: &usagi_core::infrastructure::ipc::ServerHello,
) -> usagi_core::infrastructure::ipc::Envelope {
    use usagi_core::infrastructure::ipc::{ErrorCode, ProtocolError, ResponseOutcome};

    let request = match request {
        DaemonRequest::CodexSessionCapture {
            native_session_id,
            caller_context,
        } => Some((native_session_id, caller_context)),
        _ => None,
    };
    let Some((native_session_id, caller_context)) = request else {
        return usagi_daemon::presentation::ipc::reject_unhandled_request(
            request_id,
            serde_json::Value::Null,
            hello,
        );
    };
    let result = agent
        .lock()
        .map_err(|_| ProtocolError::new(ErrorCode::Unavailable, "agent owner is unavailable"))
        .and_then(|mut agent| {
            let credential = caller_context
                .as_ref()
                .map(|context| context.credential.as_str())
                .filter(|credential| !credential.is_empty())
                .or_else(|| {
                    let (parent_pid, process_group) = peer_process.lineage?;
                    agent.hook_credential(peer_process.pid, parent_pid, process_group)
                })
                .map(str::to_owned)
                .ok_or_else(|| {
                    ProtocolError::new(
                        ErrorCode::OwnershipUnknown,
                        "Codex hook process does not belong to a live Agent runtime",
                    )
                })?;
            agent.capture_codex_session(&credential, native_session_id)
        });
    match result {
        Ok(()) => envelope(
            hello,
            request_id,
            ResponseOutcome::Ok,
            serde_json::Value::Null,
        ),
        Err(error) => envelope(
            hello,
            request_id,
            ResponseOutcome::Error(error),
            serde_json::Value::Null,
        ),
    }
}

/// Routes one private agent lifecycle phase report to the Agent owner.
///
/// Unlike the generic fallback dispatch, a body which is not a well formed phase
/// report is refused here: an agent-originated report must fail closed instead
/// of being echoed back as a success.
#[coverage(off)] // coverage: reason=composition owner=daemon expires=2027-01-31 tests=root_ipc_agent_phase_report_without_a_live_credential_fails_closed
pub(super) fn dispatch_agent_phase_report(
    agent: &SharedAgentRuntime,
    peer_process: &PeerProcess,
    request_id: usagi_core::infrastructure::ipc::RequestId,
    request: DaemonRequest,
    hello: &usagi_core::infrastructure::ipc::ServerHello,
) -> usagi_core::infrastructure::ipc::Envelope {
    use usagi_core::infrastructure::ipc::{ErrorCode, ProtocolError, ResponseOutcome};

    let request = match request {
        DaemonRequest::AgentPhaseReport {
            turn,
            phase,
            native_session_id,
            caller_context,
        } => Some((phase, native_session_id, caller_context, turn)),
        _ => None,
    };
    let result = request
        .ok_or_else(|| {
            ProtocolError::new(ErrorCode::InvalidArgument, "agent phase report is invalid")
        })
        .and_then(|(phase, native_session_id, caller_context, turn)| {
            let mut agent = agent.lock().map_err(|_| {
                ProtocolError::new(ErrorCode::Unavailable, "agent owner is unavailable")
            })?;
            let credential = caller_context
                .as_ref()
                .map(|context| context.credential.as_str())
                .filter(|credential| !credential.is_empty())
                .or_else(|| {
                    let (parent_pid, process_group) = peer_process.lineage?;
                    agent.hook_credential(peer_process.pid, parent_pid, process_group)
                })
                .map(str::to_owned)
                .ok_or_else(|| {
                    ProtocolError::new(
                        ErrorCode::OwnershipUnknown,
                        "phase hook process does not belong to a live Agent runtime",
                    )
                })?;
            agent.report_hook_phase(&credential, phase, native_session_id, turn)
        });
    let outcome = match result {
        Ok(()) => ResponseOutcome::Ok,
        Err(error) => ResponseOutcome::Error(error),
    };
    envelope(hello, request_id, outcome, serde_json::Value::Null)
}

pub(super) fn envelope(
    hello: &usagi_core::infrastructure::ipc::ServerHello,
    request_id: usagi_core::infrastructure::ipc::RequestId,
    outcome: usagi_core::infrastructure::ipc::ResponseOutcome,
    body: serde_json::Value,
) -> usagi_core::infrastructure::ipc::Envelope {
    usagi_core::infrastructure::ipc::Envelope {
        protocol: hello.protocol,
        daemon_generation: hello.daemon_generation.clone(),
        kind: usagi_core::infrastructure::ipc::EnvelopeKind::Response {
            request_id,
            outcome,
            body,
        },
    }
}

pub(super) const fn unexpected_daemon_error(code: ErrorCode) -> bool {
    match code {
        ErrorCode::ProtocolMismatch
        | ErrorCode::CapabilityMissing
        | ErrorCode::GenerationMismatch
        | ErrorCode::Unauthenticated
        | ErrorCode::PermissionDenied
        | ErrorCode::ResourceExhausted
        | ErrorCode::Backpressure
        | ErrorCode::DeadlineExceeded
        | ErrorCode::OwnershipUnknown
        | ErrorCode::Unavailable
        | ErrorCode::Internal => true,
        ErrorCode::InvalidArgument
        | ErrorCode::NotFound
        | ErrorCode::StaleTarget
        | ErrorCode::GenerationRolledOver
        | ErrorCode::RevisionConflict
        | ErrorCode::IdempotencyConflict
        | ErrorCode::IdempotencyExpired
        | ErrorCode::SequenceGap
        | ErrorCode::Busy
        | ErrorCode::Cancelled
        | ErrorCode::ResyncRequired => false,
    }
}

pub(super) const fn expected_client_disconnect(kind: std::io::ErrorKind) -> bool {
    matches!(
        kind,
        std::io::ErrorKind::BrokenPipe
            | std::io::ErrorKind::ConnectionAborted
            | std::io::ErrorKind::ConnectionReset
            | std::io::ErrorKind::Interrupted
            | std::io::ErrorKind::NotConnected
            | std::io::ErrorKind::UnexpectedEof
    )
}

pub(super) fn daemon_request_surface(body: &serde_json::Value) -> &'static str {
    match body.get("kind").and_then(serde_json::Value::as_str) {
        Some("mcp_child_claim") => "mcp_child_claim",
        Some("rollover") => "rollover",
        Some("tenant") => "tenant",
        Some("session") => "session",
        Some(
            "agent"
            | "agent_inventory"
            | "agent_workspace_observation"
            | "diagnose_agents"
            | "plan_daemon_restart_agents"
            | "restart_agents"
            | "resume_agent"
            | "resume_agent_headless"
            | "resume_agent_with_current_integration",
        ) => "agent",
        Some("codex_session_capture") => "codex_session_capture",
        Some("agent_phase_report") => "agent_phase_report",
        Some("dispatch") => "dispatch",
        Some("metrics") => "metrics",
        Some("pr" | "pr_batch" | "pr_dismiss") => "pr",
        Some("dispatch_tool") => "dispatch_tool",
        Some("user_decision") => "user_decision",
        Some("restore_plan") => "restore_plan",
        Some("terminal") => "terminal",
        Some(_) => "generic",
        None => "unknown",
    }
}

pub(super) fn safe_log_token(value: &str) -> String {
    value
        .bytes()
        .take(128)
        .map(|byte| match byte {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b':' => char::from(byte),
            _ => '_',
        })
        .collect()
}

pub(super) fn unexpected_daemon_response_entry(
    surface: &str,
    response: &Envelope,
) -> Option<String> {
    let EnvelopeKind::Response {
        request_id,
        outcome: ResponseOutcome::Error(error),
        ..
    } = &response.kind
    else {
        return None;
    };
    if !unexpected_daemon_error(error.code) {
        return None;
    }
    let request_id = safe_log_token(&request_id.0);
    let error_id = safe_log_token(&error.error_id);
    Some(format!(
        "daemon request failed: surface={surface} request={} code={:?} retry={:?} side_effect={:?} error_id={} message={}",
        request_id, error.code, error.retry_mode, error.side_effect, error_id, error.message,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn organization_projection_is_rooted_bounded_and_cycle_safe() {
        let parent = SessionId::new();
        let child = SessionId::new();
        let names = BTreeMap::from([(parent, "parent".to_owned()), (child, "child".to_owned())]);
        let parents = BTreeMap::from([(parent, None), (child, Some(parent))]);

        assert_eq!(
            session::session_organization(child, &names, &parents),
            (
                Some("parent".to_owned()),
                2,
                vec![
                    "Director".to_owned(),
                    "parent".to_owned(),
                    "child".to_owned(),
                ],
            )
        );

        let cycle = BTreeMap::from([(parent, Some(child)), (child, Some(parent))]);
        let (_, depth, path) = session::session_organization(child, &names, &cycle);
        assert_eq!(depth, 2);
        assert_eq!(path.len(), 3);

        let missing = BTreeMap::from([(child, Some(SessionId::new()))]);
        assert_eq!(
            session::session_organization(child, &names, &missing),
            (None, 1, vec!["Director".to_owned(), "child".to_owned()],)
        );
    }

    #[test]
    fn pure_dispatch_helpers_cover_session_credential_pr_and_decision_conversions() {
        use usagi_core::domain::pr_inventory::{PrEntry, PrState, canonicalize};
        use usagi_core::domain::user_decision::UserDecisionError;
        use usagi_core::infrastructure::ipc::PrSnapshot;

        let converted = UserDecisionDispatchError::from(UserDecisionError::Terminal);
        assert!(matches!(
            converted,
            UserDecisionDispatchError::Decision(UserDecisionError::Terminal)
        ));

        let session_id = SessionId::new();
        let snapshot = serde_json::json!({
            "sessions": [
                {"name": "alpha", "lifecycle": "Available", "session_id": session_id},
            ]
        });
        assert_eq!(session_id_by_name(&snapshot, "alpha"), None);
        let snapshot = serde_json::json!({
            "sessions": [
                {"name": "alpha", "lifecycle": "available", "session_id": session_id},
            ]
        });
        assert_eq!(session_id_by_name(&snapshot, "alpha"), Some(session_id));
        assert_eq!(session_id_by_name(&snapshot, "missing"), None);

        for kind in [
            "agent_inventory",
            "resume_agent",
            "resume_agent_headless",
            "dispatch_tool",
        ] {
            assert_eq!(
                request_mcp_credential(&serde_json::json!({
                    "kind": kind,
                    "caller_context": {"credential": "from-context"},
                    "payload": {"_caller_credential": "from-payload"},
                })),
                Some("from-context")
            );
        }
        assert_eq!(
            request_mcp_credential(&serde_json::json!({
                "kind": "session",
                "caller_context": {"credential": "from-context"},
                "payload": {"_caller_credential": "from-payload"},
            })),
            Some("from-payload")
        );
        assert_eq!(
            request_mcp_credential(&serde_json::json!({
                "kind": "terminal",
                "caller_context": {"credential": "from-context"},
            })),
            None
        );
        assert_eq!(request_mcp_credential(&serde_json::json!({})), None);

        let entry = |state: PrState, head_oid: Option<&str>| {
            let mut pr =
                PrEntry::new(canonicalize("https://github.com/example/repo/pull/1").unwrap());
            pr.state = state;
            pr.head_oid = head_oid.map(str::to_owned);
            pr
        };
        assert_eq!(exact_merged_pr_head(None, Some("abc".to_owned())), None);
        let pr_snapshot = PrSnapshot {
            session_id,
            revision: 1,
            entries: vec![
                entry(PrState::Open, Some("abc")),
                entry(PrState::Merged, Some("def")),
            ],
        };
        assert_eq!(exact_merged_pr_head(Some(pr_snapshot.clone()), None), None);
        assert_eq!(
            exact_merged_pr_head(Some(pr_snapshot.clone()), Some("abc".to_owned())),
            None
        );
        assert_eq!(
            exact_merged_pr_head(Some(pr_snapshot), Some("def".to_owned())),
            Some("def".to_owned())
        );
    }
}
