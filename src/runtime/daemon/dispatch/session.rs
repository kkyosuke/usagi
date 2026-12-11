//! Session-family request handling: the action table, delegation, and the
//! helpers both depend on.
//!
//! This lives beside the dispatch table rather than inside it because the table
//! itself has a line budget (`tests/architecture.rs`) that the rest of the
//! daemon has to fit inside, and because the session family is the one that
//! grows: every new session tool lands here.
//!
//! Visibility says how far each item reaches: `pub(in crate::runtime::daemon)`
//! for the four the daemon module's own recovery and tests call, `pub(super)`
//! for what only the dispatch table calls, and private for the rest.

use super::{
    BTreeMap, BTreeSet, ConnectionWorkspace, DispatchStore, SessionDispatchContext, SessionId,
    SessionRuntimeError, SharedAgentRuntime, SharedSessionRuntime, SystemGit, TeardownSignal,
    WorkspaceId, best_effort_merged_pr_head, clean_orphan_session_resources,
    dispatch_agent_after_preflight, launch_context, perform_compensating_remove, perform_create,
    perform_delegated_create, perform_remove_with_merged_head, record_session_lineage, scratchpad,
    session_id_by_name,
};

pub(super) fn session_organization(
    id: SessionId,
    names: &BTreeMap<SessionId, String>,
    parents: &BTreeMap<SessionId, Option<SessionId>>,
) -> (Option<String>, usize, Vec<String>) {
    let parent = parents.get(&id).copied().flatten();
    let parent_name = parent.and_then(|parent| names.get(&parent).cloned());
    let mut lineage = Vec::new();
    let mut cursor = Some(id);
    let mut seen = BTreeSet::new();
    while let Some(member) = cursor
        && seen.insert(member)
    {
        lineage.push(member);
        cursor = parents
            .get(&member)
            .copied()
            .flatten()
            .filter(|parent| names.contains_key(parent));
    }
    lineage.reverse();
    let mut path = vec!["Director".to_owned()];
    path.extend(
        lineage
            .iter()
            .filter_map(|member| names.get(member).cloned()),
    );
    (parent_name, lineage.len(), path)
}

// 1 つの決定表を分けると読み手が追う状態が増えるため、この関数はまとめて置く。
#[allow(clippy::too_many_lines)]
#[coverage(off)] // coverage: reason=composition owner=daemon expires=2027-01-31 tests=production_delegate_brief_immediately_dispatches_an_isolated_triage_worker
pub(super) fn dispatch_session_action(
    context: &SessionDispatchContext<'_>,
    action: usagi_core::infrastructure::ipc::SessionAction,
    operation_id: &str,
    payload: &serde_json::Value,
) -> Result<usagi_daemon::usecase::session_runtime::SessionReply, SessionRuntimeError> {
    use usagi_core::infrastructure::ipc::SessionAction;
    use usagi_daemon::usecase::agent_ipc::PromptMode;
    use usagi_daemon::usecase::session_runtime::perform_status;

    let bound = context.bound;
    let teardown = context.teardown;
    let agent = context.agent;
    let pr_inventory = context.pr_inventory;

    let authenticated_caller = payload
        .get("_caller_credential")
        .and_then(serde_json::Value::as_str)
        .map(|credential| {
            agent
                .lock()
                .map_err(|_| SessionRuntimeError::Storage)?
                .mcp_dispatch_context(credential)
                .ok_or(SessionRuntimeError::ScopeUnavailable)
        })
        .transpose()?;

    let reply = |body: serde_json::Value| {
        let revision = bound
            .sessions()
            .lock()
            .ok()
            .and_then(|runtime| runtime.revision().ok())
            .unwrap_or_default();
        Ok(usagi_daemon::usecase::session_runtime::SessionReply {
            operation_id: operation_id.to_owned(),
            revision,
            body,
        })
    };
    let string = |key: &str| {
        payload
            .get(key)
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .ok_or(SessionRuntimeError::InvalidRequest)
    };
    let caller_scope = || {
        let credential = string("_caller_credential")?;
        let session_id = agent
            .lock()
            .map_err(|_| SessionRuntimeError::Storage)?
            .caller_session(credential)
            .ok_or(SessionRuntimeError::ScopeUnavailable)?;
        bound
            .sessions()
            .lock()
            .map_err(|_| SessionRuntimeError::Storage)?
            .session_scope_by_id(session_id)
    };
    let bound_workspace = || {
        bound
            .sessions()
            .lock()
            .map_err(|_| SessionRuntimeError::Storage)?
            .workspace_id()
            .map_err(|_| SessionRuntimeError::Storage)
    };
    if let Some(authenticated) = authenticated_caller.as_ref()
        && authenticated.workspace_id != bound_workspace()?
    {
        return Err(SessionRuntimeError::ScopeUnavailable);
    }
    let caller = authenticated_caller
        .as_ref()
        .map(|authenticated| &authenticated.caller);
    let target_session = |name: &str| {
        let sessions = bound
            .sessions()
            .lock()
            .map_err(|_| SessionRuntimeError::Storage)?;
        if let Some(caller) = caller {
            sessions.created_session_id(name, caller)
        } else {
            sessions.session_id(name)
        }
    };
    let authorize_create_or_reuse = |name: &str| {
        if let Some(caller) = caller {
            bound
                .sessions()
                .lock()
                .map_err(|_| SessionRuntimeError::Storage)?
                .authorize_create_or_reuse(name, caller)?;
        }
        Ok::<(), SessionRuntimeError>(())
    };

    match action {
        SessionAction::Agents => {
            let workspace = bound_workspace()?;
            let sessions = bound
                .sessions()
                .lock()
                .map_err(|_| SessionRuntimeError::Storage)?;
            let visible = caller
                .map(|caller| sessions.created_session_ids(caller))
                .transpose()?;
            let snapshot = sessions.snapshot()?;
            drop(sessions);
            let inventory = agent
                .lock()
                .map_err(|_| SessionRuntimeError::Storage)?
                .inventory(workspace);
            reply(named_agent_inventory(
                &snapshot,
                inventory,
                visible.as_ref(),
            ))
        }
        SessionAction::List | SessionAction::Status | SessionAction::Overview => {
            let visible = caller
                .map(|caller| {
                    bound
                        .sessions()
                        .lock()
                        .map_err(|_| SessionRuntimeError::Storage)?
                        .created_session_ids(caller)
                })
                .transpose()?;
            let mut status = if action == SessionAction::Status {
                perform_status(bound.sessions(), &SystemGit, operation_id)?
            } else {
                bound
                    .sessions()
                    .lock()
                    .map_err(|_| SessionRuntimeError::Storage)?
                    .handle(action, operation_id, payload)?
            };
            let workspace = bound_workspace()?;
            let conversations = bound
                .sessions()
                .lock()
                .map_err(|_| SessionRuntimeError::Storage)?
                .session_conversations()?;
            let agent_observations = agent
                .lock()
                .map_err(|_| SessionRuntimeError::Storage)?
                .session_observations(workspace)
                .map_err(|_| SessionRuntimeError::Storage)?;
            let runtime_observation = |id, names: &_, parents: &_| {
                use usagi_core::infrastructure::session_snapshot::SessionRuntimeObservation;

                let (parent_session_name, organization_depth, organization_path) =
                    session_organization(id, names, parents);
                let observation = agent_observations.get(&id).copied().unwrap_or_default();
                SessionRuntimeObservation {
                    creator_continuation: conversations.get(&id).and_then(|value| value.creator),
                    director_continuation: conversations.get(&id).and_then(|value| value.director),
                    agent_phase: observation.phase,
                    agent_resumable: observation.resumable,
                    agent_resume_reason: observation.resume_reason,
                    agent_status: observation.status,
                    parent_session_name,
                    organization_depth,
                    organization_path,
                }
            };
            status.body = match action {
                SessionAction::List | SessionAction::Overview => {
                    use usagi_core::infrastructure::session_snapshot::SessionListSnapshot;

                    let snapshot = serde_json::from_value::<SessionListSnapshot>(status.body)
                        .map_err(|_| SessionRuntimeError::Storage)?;
                    let names = snapshot
                        .sessions
                        .iter()
                        .map(|item| (item.session.session_id, item.session.name.clone()))
                        .collect::<BTreeMap<_, _>>();
                    let parents = snapshot
                        .sessions
                        .iter()
                        .map(|item| (item.session.session_id, item.session.parent_session_id))
                        .collect::<BTreeMap<_, _>>();
                    let sessions = snapshot
                        .sessions
                        .into_iter()
                        .filter(|item| {
                            visible
                                .as_ref()
                                .is_none_or(|visible| visible.contains(&item.session.session_id))
                        })
                        .map(|mut item| {
                            item.runtime = Some(runtime_observation(
                                item.session.session_id,
                                &names,
                                &parents,
                            ))
                            .into();
                            item
                        })
                        .collect();
                    serde_json::to_value(SessionListSnapshot {
                        workspace_id: snapshot.workspace_id,
                        root_worktree_id: snapshot.root_worktree_id,
                        revision: snapshot.revision,
                        sessions,
                    })
                    .map_err(|_| SessionRuntimeError::Storage)?
                }
                SessionAction::Status => {
                    use usagi_core::infrastructure::session_snapshot::SessionStatusSnapshot;

                    let snapshot = serde_json::from_value::<SessionStatusSnapshot>(status.body)
                        .map_err(|_| SessionRuntimeError::Storage)?;
                    let names = snapshot
                        .sessions
                        .iter()
                        .map(|item| (item.session_id, item.name.clone()))
                        .collect::<BTreeMap<_, _>>();
                    let parents = snapshot
                        .sessions
                        .iter()
                        .map(|item| (item.session_id, item.parent_session_id))
                        .collect::<BTreeMap<_, _>>();
                    let sessions = snapshot
                        .sessions
                        .into_iter()
                        .filter(|item| {
                            visible
                                .as_ref()
                                .is_none_or(|visible| visible.contains(&item.session_id))
                        })
                        .map(|mut item| {
                            item.runtime = runtime_observation(item.session_id, &names, &parents);
                            item
                        })
                        .collect();
                    serde_json::to_value(SessionStatusSnapshot {
                        workspace_id: snapshot.workspace_id,
                        revision: snapshot.revision,
                        sessions,
                    })
                    .map_err(|_| SessionRuntimeError::Storage)?
                }
                _ => unreachable!(),
            };
            Ok(status)
        }
        SessionAction::Prompt => {
            let name = string("name")?;
            let prompt = string("prompt")?;
            let target = if name == ":root" {
                if caller.is_some() {
                    return Err(SessionRuntimeError::PermissionDenied);
                }
                None
            } else {
                Some(target_session(name)?)
            };
            let mode = match payload
                .get("mode")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("live")
            {
                "queue" => PromptMode::Queue,
                "live" => PromptMode::Live,
                _ => return Err(SessionRuntimeError::InvalidRequest),
            };
            let workspace = bound_workspace()?;
            let delegation = authenticated_caller
                .as_ref()
                .filter(|_| target.is_some())
                .and_then(|authenticated| {
                    usagi_core::domain::id::OperationId::parse(operation_id)
                        .ok()
                        .map(|op| (authenticated.caller.clone(), op))
                });
            let delivery = agent
                .lock()
                .map_err(|_| SessionRuntimeError::Storage)?
                .prompt_with_caller(workspace, target, prompt, mode, delegation)
                .map_err(|error| SessionRuntimeError::AgentFailure {
                    code: error.code,
                    message: error.message,
                })?;
            reply(
                serde_json::json!({"name": name, "delivered_to": delivery.delivered_to, "queued": delivery.queued}),
            )
        }
        SessionAction::Complete => {
            let message = string("message")?;
            let credential = string("_caller_credential")?;
            let scope = caller_scope()?;
            let delivery = agent
                .lock()
                .map_err(|_| SessionRuntimeError::Storage)?
                .report_from_mcp(
                    credential,
                    None,
                    usagi_core::domain::agent::InboxKind::Completed,
                    message.to_owned(),
                    None,
                )
                .map_err(|error| SessionRuntimeError::Delivery(error.message))?;
            reply(serde_json::json!({
                "session_id": scope.session_id,
                "reported_to": delivery.delivered_to,
                "delivered_to": "inbox",
                "already_reported": !delivery.accepted,
            }))
        }
        SessionAction::Pr => {
            let (name, id) = if payload.get("name").is_some() {
                let name = string("name")?;
                (name.to_owned(), target_session(name)?)
            } else {
                let id = caller_scope()?.session_id;
                let lifecycle = bound
                    .sessions()
                    .lock()
                    .map_err(|_| SessionRuntimeError::Storage)?
                    .snapshot()
                    .map_err(|_| SessionRuntimeError::Storage)?;
                let name = lifecycle
                    .get("sessions")
                    .and_then(serde_json::Value::as_array)
                    .and_then(|sessions| {
                        sessions.iter().find(|session| {
                            session.get("session_id") == Some(&serde_json::json!(id))
                                && session.get("lifecycle").and_then(serde_json::Value::as_str)
                                    == Some("available")
                        })
                    })
                    .and_then(|session| session.get("name"))
                    .and_then(serde_json::Value::as_str)
                    .ok_or(SessionRuntimeError::ScopeUnavailable)?
                    .to_owned();
                (name, id)
            };
            let snapshot = pr_inventory
                .lock()
                .map_err(|_| SessionRuntimeError::Storage)?
                .snapshot(id)
                .map_err(|_| SessionRuntimeError::Storage)?;
            let merged = snapshot
                .entries
                .iter()
                .any(|entry| entry.state == usagi_core::domain::pr_inventory::PrState::Merged);
            reply(
                serde_json::json!({"name": name, "session_id": id, "revision": snapshot.revision, "merged": merged, "pr": snapshot.entries}),
            )
        }
        SessionAction::NoteGet
        | SessionAction::NoteUpdate
        | SessionAction::TodoList
        | SessionAction::TodoAdd
        | SessionAction::TodoUpdate
        | SessionAction::TodoRemove
        | SessionAction::DecisionList
        | SessionAction::DecisionLog => {
            let scope = caller_scope()?;
            let workspace = bound.tenant.root();
            let name = scope
                .path
                .file_name()
                .and_then(|name| name.to_str())
                .ok_or(SessionRuntimeError::ScopeUnavailable)?;
            usagi_core::infrastructure::session_notes::load(
                workspace,
                scope.session_id,
                name,
                &scope.path,
            )
            .map_err(|_| SessionRuntimeError::Storage)?;
            let body = scratchpad::read_or_write(
                action,
                payload,
                workspace,
                usagi_core::usecase::note::Target::Managed(scope.session_id),
            )?;
            reply(serde_json::json!({"session_id": scope.session_id, "scratchpad": body}))
        }
        SessionAction::DelegateBrief => reply(delegate_brief(context, operation_id, payload)?),
        // Create runs its heavy Git worktree build with the shared session lock
        // released, so a long `git worktree add` never freezes concurrent
        // readers (session list, terminal poll, user-decision list) on the
        // daemon. The fast durable transitions still run under the lock.
        SessionAction::Create => {
            let caller_context = super::github_source::CreateCallerContext::from_authenticated(
                authenticated_caller.as_ref(),
            );
            let source_request = super::github_source::extract_create_source_request(payload)?;
            if let Some(authenticated) = authenticated_caller.as_ref() {
                let existing_name = match &source_request {
                    super::github_source::CreateSourceRequest::Named(name) => Some(name.as_str()),
                    super::github_source::CreateSourceRequest::FromGitHub {
                        explicit_name, ..
                    } => explicit_name.as_deref(),
                };
                let _ = authorize_delegation(
                    bound,
                    agent,
                    &authenticated.caller,
                    payload.get("role"),
                    existing_name,
                    None,
                )?;
            }
            let (mut created, effective_name, resolved_source) = match source_request {
                super::github_source::CreateSourceRequest::Named(name) => {
                    authorize_create_or_reuse(&name)?;
                    let create_payload = super::github_source::build_create_payload(
                        payload,
                        &name,
                        None,
                        caller_context,
                        None,
                    );
                    let created = perform_create(
                        bound.sessions(),
                        &SystemGit,
                        operation_id,
                        &create_payload,
                    )?;
                    (created, Some(name), None)
                }
                super::github_source::CreateSourceRequest::FromGitHub {
                    explicit_name,
                    source,
                } => {
                    let needs_derived_delegation_check =
                        authenticated_caller.is_some() && explicit_name.is_none();
                    let authorize = |candidate: &str| {
                        authorize_create_or_reuse(candidate)?;
                        if needs_derived_delegation_check
                            && let Some(authenticated) = authenticated_caller.as_ref()
                        {
                            let _ = authorize_delegation(
                                bound,
                                agent,
                                &authenticated.caller,
                                payload.get("role"),
                                Some(candidate),
                                None,
                            )?;
                        }
                        Ok(())
                    };
                    let outcome = super::github_source::perform_github_source_create(
                        bound.sessions(),
                        &SystemGit,
                        bound.tenant.root(),
                        super::github_source::GitHubCreateRequest {
                            operation_id,
                            payload,
                            explicit_name,
                            source: &source,
                            caller: caller_context,
                        },
                        &authorize,
                    )?;
                    (outcome.reply, outcome.effective_name, outcome.resolved)
                }
            };
            let mut target_id = None;
            if let Some(effective_name) = effective_name {
                let id = record_session_lineage(
                    agent,
                    bound_workspace()?,
                    &created.body,
                    &effective_name,
                )?;
                target_id = Some(id);
                created.body["created_session"] = serde_json::json!(&effective_name);
                if let Some(resolved) = resolved_source.as_ref() {
                    super::github_source::seed_session_memo(
                        bound.tenant.root(),
                        id,
                        &resolved.initial_memo,
                    );
                    created.body["source"] =
                        super::github_source::source_summary_json(&resolved.metadata);
                }
            }
            if caller.is_some() {
                super::github_source::scope_create_reply_for_caller(&mut created.body, target_id);
            }
            Ok(created)
        }
        // Remove goes further: it answers as soon as the session is durably
        // `Deleting` and hands the unbounded worktree teardown to the daemon's
        // teardown worker. Keeping the teardown on this connection would hold
        // the reply past every client attempt deadline for a session with a
        // multi-gigabyte `target/`.
        SessionAction::Remove => {
            let name = string("name")?;
            let (id, branch_head) =
                usagi_daemon::usecase::session_runtime::perform_removal_identity(
                    bound.sessions(),
                    &SystemGit,
                    name,
                )?;
            if let Some(caller) = caller {
                let target = bound
                    .sessions()
                    .lock()
                    .map_err(|_| SessionRuntimeError::Storage)?
                    .created_session_record_id(name, caller)?;
                if id != target {
                    return Err(SessionRuntimeError::PermissionDenied);
                }
            }
            let merged_head_oid = best_effort_merged_pr_head(pr_inventory, id, branch_head);
            let mut remove_payload = payload.clone();
            remove_payload["parent_session_id"] =
                serde_json::json!(caller.and_then(|caller| caller.session_id));
            remove_payload["creator_agent_id"] =
                serde_json::json!(caller.map(|caller| caller.agent_id));
            perform_remove_with_merged_head(
                bound.sessions(),
                teardown,
                operation_id,
                &remove_payload,
                merged_head_oid,
            )
        }
        SessionAction::Sleep => match parse_sleep_request(payload, authenticated_caller.is_some())?
        {
            SleepRequest::All => {
                let (slept_agents, slept_sessions, skipped_sessions) =
                    sleep_all_sessions(bound.sessions(), agent)?;
                let mut snapshot = dispatch_session_action(
                    context,
                    SessionAction::List,
                    operation_id,
                    &serde_json::json!({}),
                )?;
                snapshot.body["slept"] = serde_json::json!(slept_agents);
                snapshot.body["slept_sessions"] = serde_json::json!(slept_sessions);
                snapshot.body["skipped_sessions"] = serde_json::json!(skipped_sessions);
                snapshot.body["all"] = serde_json::json!(true);
                snapshot.body["session_retained"] = serde_json::json!(true);
                Ok(snapshot)
            }
            SleepRequest::Named(name) => {
                let id = target_session(&name)?;
                let slept = sleep_single_session(agent, id)?;
                let list_payload = if let Some(credential) = payload.get("_caller_credential") {
                    serde_json::json!({ "_caller_credential": credential })
                } else {
                    serde_json::json!({})
                };
                let mut snapshot = dispatch_session_action(
                    context,
                    SessionAction::List,
                    operation_id,
                    &list_payload,
                )?;
                snapshot.body["slept"] = serde_json::json!(slept);
                snapshot.body["slept_session"] = serde_json::json!(name);
                snapshot.body["session_retained"] = serde_json::json!(true);
                Ok(snapshot)
            }
        },
        SessionAction::KeepAlive => {
            let (name, keep_alive) =
                parse_keep_alive_request(payload, authenticated_caller.is_some())?;
            let id = target_session(&name)?;
            set_session_keep_alive(bound.sessions(), id, keep_alive)?;
            let list_payload = if let Some(credential) = payload.get("_caller_credential") {
                serde_json::json!({ "_caller_credential": credential })
            } else {
                serde_json::json!({})
            };
            let mut snapshot =
                dispatch_session_action(context, SessionAction::List, operation_id, &list_payload)?;
            snapshot.body["keep_alive"] = serde_json::json!(keep_alive);
            snapshot.body["keep_alive_session"] = serde_json::json!(name);
            Ok(snapshot)
        }
        SessionAction::Cache => {
            if authenticated_caller.is_some() {
                return Err(SessionRuntimeError::InvalidRequest);
            }
            let request =
                usagi_daemon::usecase::session_cache_jobs::CacheJobRequest::from_payload(payload)
                    .map_err(|_| SessionRuntimeError::InvalidRequest)?;
            let body = context
                .cache_jobs
                .reply(bound.tenant.workspace_id(), operation_id, request)
                .map_err(|error| SessionRuntimeError::DurableFailure(error.to_owned()))?;
            // Admission and status never need a lifecycle snapshot. Reading its
            // revision here would wait on cache detachment's session lock.
            Ok(usagi_daemon::usecase::session_runtime::SessionReply {
                operation_id: operation_id.to_owned(),
                revision: 0,
                body,
            })
        }
        SessionAction::Clean => {
            if authenticated_caller.is_some() {
                return Err(SessionRuntimeError::InvalidRequest);
            }
            let flag = |name| match payload.get(name) {
                None => Ok(false),
                Some(serde_json::Value::Bool(value)) => Ok(*value),
                Some(_) => Err(SessionRuntimeError::InvalidRequest),
            };
            let apply = flag("apply")?;
            let force = flag("force")?;
            if force && !apply {
                return Err(SessionRuntimeError::InvalidRequest);
            }
            let target = payload
                .get("target")
                .map(|value| {
                    serde_json::from_value::<usagi_core::usecase::clean::CleanTarget>(value.clone())
                        .map_err(|_| SessionRuntimeError::InvalidRequest)
                })
                .transpose()?;
            reply(clean_orphan_session_resources(
                bound,
                Some(agent),
                apply,
                force,
                target.as_ref(),
            )?)
        }
    }
}

/// Reads a delegation's `agent` selector, which names a runtime and model and
/// nothing else.
///
/// An `agent.id` is refused rather than resolved. No existing Agent can belong to
/// a session the same request is about to create, so the dispatch ownership check
/// would reject every such selector — after the worktree already existed. The
/// tool schema no longer advertises that branch and this is the daemon-side half
/// of the same rule.
#[coverage(off)] // coverage: reason=composition owner=daemon expires=2027-01-31 tests=production_delegate_brief_publishes_and_accepts_only_a_new_agent_selector
fn new_agent_selector(
    selector: Option<&serde_json::Value>,
) -> Result<
    (
        usagi_core::domain::agent::AgentProfileId,
        usagi_core::domain::agent::ModelSelector,
    ),
    SessionRuntimeError,
> {
    use usagi_core::domain::agent::{AgentProfileId, ModelSelector};

    let selector = selector
        .and_then(serde_json::Value::as_object)
        .filter(|selector| selector.len() == 2 && !selector.contains_key("id"))
        .ok_or(SessionRuntimeError::InvalidRequest)?;
    let field = |key: &str| {
        selector
            .get(key)
            .cloned()
            .unwrap_or(serde_json::Value::Null)
    };
    Ok((
        serde_json::from_value::<AgentProfileId>(field("runtime"))
            .map_err(|_| SessionRuntimeError::InvalidRequest)?,
        serde_json::from_value::<ModelSelector>(field("model"))
            .map_err(|_| SessionRuntimeError::InvalidRequest)?,
    ))
}

/// Applies configured company-role authority before any delegated side effect.
/// Catalogs without a `delegation` block keep their established permissive
/// behavior; once a block is present the daemon owns every decision.
pub(super) struct DelegationPermit {
    store: Option<usagi_core::infrastructure::store::dispatch::DispatchStore>,
    operation_id: Option<usagi_core::domain::id::OperationId>,
}

#[coverage(off)] // coverage: reason=composition owner=daemon expires=2027-01-31 tests=production_delegate_brief_counts_active_children_against_concurrency
impl DelegationPermit {
    const fn inert() -> Self {
        Self {
            store: None,
            operation_id: None,
        }
    }
}

#[coverage(off)] // coverage: reason=composition owner=daemon expires=2027-01-31 tests=production_delegate_brief_counts_active_children_against_concurrency
impl Drop for DelegationPermit {
    fn drop(&mut self) {
        if let (Some(store), Some(operation_id)) = (&self.store, self.operation_id) {
            let _ = store.release_delegation(operation_id);
        }
    }
}

/// Checks delegation policy (`enabled`, `child_roles`, `max_depth`) and, when
/// `operation_id` is `Some`, reserves a worker concurrency slot. `session_create`
/// passes `None` (no worker spawned yet); dispatch paths pass `Some(operation_id)`.
#[coverage(off)] // coverage: reason=composition owner=daemon expires=2027-01-31 tests=production_delegate_brief_counts_active_children_against_concurrency
pub(super) fn authorize_delegation(
    bound: &ConnectionWorkspace,
    agent: &SharedAgentRuntime,
    caller: &usagi_core::domain::agent::CallerRef,
    requested_role: Option<&serde_json::Value>,
    existing_session_name: Option<&str>,
    operation_id: Option<&str>,
) -> Result<DelegationPermit, SessionRuntimeError> {
    use usagi_core::domain::role::{RoleId, RoleScope};
    use usagi_core::infrastructure::store::dispatch::DelegationReservationOutcome;

    let requested = requested_role
        .filter(|value| !value.is_null())
        .cloned()
        .map(serde_json::from_value::<RoleId>)
        .transpose()
        .map_err(|_| SessionRuntimeError::InvalidRequest)?;
    let sessions = bound
        .sessions()
        .lock()
        .map_err(|_| SessionRuntimeError::Storage)?;
    let catalog = sessions.effective_role_catalog()?;
    let parent_role = match caller.session_id {
        Some(id) => sessions.session_role(id)?,
        None => catalog
            .resolve(None, RoleScope::Root)
            .map_err(|error| SessionRuntimeError::InvalidRole(error.to_string()))?,
    };
    let effective_requested = match requested {
        Some(role) => Some(role),
        None => match existing_session_name {
            Some(name) => sessions
                .existing_session_role_for_caller(name, caller)?
                .flatten(),
            None => None,
        },
    };
    let child_role = catalog
        .resolve(effective_requested.as_ref(), RoleScope::Session)
        .map_err(|error| SessionRuntimeError::InvalidRole(error.to_string()))?;
    let Some(policy) = parent_role
        .as_ref()
        .and_then(|role| catalog.roles.get(role))
        .and_then(|definition| definition.delegation.as_ref())
    else {
        return Ok(DelegationPermit::inert());
    };
    if !policy.enabled {
        return Err(SessionRuntimeError::InvalidRole(
            "caller role is not allowed to delegate".into(),
        ));
    }
    let child_role = child_role.ok_or_else(|| {
        SessionRuntimeError::InvalidRole("delegation requires an authorized child role".into())
    })?;
    if !policy.child_roles.contains(&child_role) {
        return Err(SessionRuntimeError::InvalidRole(format!(
            "caller role may not delegate to role \"{child_role}\""
        )));
    }
    drop(sessions);

    let runtime = agent.lock().map_err(|_| SessionRuntimeError::Storage)?;
    let store = runtime.dispatch_store();
    let depth = store
        .delegation_depth(caller)
        .map_err(|_| SessionRuntimeError::Storage)?;
    if depth.saturating_add(1) > policy.max_depth {
        return Err(SessionRuntimeError::InvalidRole(format!(
            "delegation depth limit ({}) reached",
            policy.max_depth
        )));
    }
    let Some(operation_id) = operation_id else {
        return Ok(DelegationPermit::inert());
    };
    let operation_id = usagi_core::domain::id::OperationId::parse(operation_id)
        .map_err(|_| SessionRuntimeError::InvalidRequest)?;
    match store
        .reserve_delegation(caller, operation_id, policy.max_concurrency)
        .map_err(|_| SessionRuntimeError::Storage)?
    {
        DelegationReservationOutcome::Reserved => Ok(DelegationPermit {
            store: Some(store.clone()),
            operation_id: Some(operation_id),
        }),
        DelegationReservationOutcome::AlreadyAdmitted => Ok(DelegationPermit::inert()),
        DelegationReservationOutcome::LimitReached => {
            Err(SessionRuntimeError::InvalidRole(format!(
                "delegation concurrency limit ({}) reached",
                policy.max_concurrency
            )))
        }
        DelegationReservationOutcome::InProgress => Err(SessionRuntimeError::InvalidRole(
            "delegation operation is already in progress".into(),
        )),
    }
}

pub(in crate::runtime::daemon) fn required_payload_string<'a>(
    payload: &'a serde_json::Value,
    key: &str,
) -> Result<&'a str, SessionRuntimeError> {
    payload
        .get(key)
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or(SessionRuntimeError::InvalidRequest)
}

/// Creates a session for a brief (named or seeded from a GitHub PR/Issue) and
/// dispatches a fresh worker into it, as one operation that either takes effect
/// completely or leaves nothing.
///
/// The order is what makes that true. Every rejection the daemon can decide
/// without a side effect — the selector, the caller, the runtime/model
/// allowlist, the runtime executable, an operation that already owns an
/// admission — is decided before the worktree exists. Only after that does the
/// create run, and a dispatch that then fails definitively is rolled back by the
/// same durable teardown `session_remove` uses, which the daemon resumes across
/// a restart. A dispatch whose spawn outcome is *unknown* is deliberately not
/// rolled back: the worktree may already hold a running worker, so the caller
/// gets the session and run identity to reconcile instead.
#[coverage(off)]
// coverage: reason=composition owner=daemon expires=2027-01-31 tests=production_delegate_brief_immediately_dispatches_an_isolated_triage_worker
#[allow(clippy::too_many_lines)] // Atomic create, reservation, spawn, compensation, and recovery stay visible as one transaction.
fn delegate_brief(
    context: &SessionDispatchContext<'_>,
    operation_id: &str,
    payload: &serde_json::Value,
) -> Result<serde_json::Value, SessionRuntimeError> {
    use usagi_core::infrastructure::ipc::{DispatchAgentIntent, DispatchIntent};

    let bound = context.bound;
    let teardown = context.teardown;
    let agent = context.agent;

    let brief = required_payload_string(payload, "brief")?;
    let suffix = operation_id
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .take(8)
        .collect::<String>();
    let has_github_source = payload.get("pr").is_some_and(|value| !value.is_null())
        || payload.get("issue").is_some_and(|value| !value.is_null());
    let source_request = if has_github_source {
        super::github_source::extract_create_source_request(payload)?
    } else {
        let name = payload
            .get("name")
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map_or_else(|| format!("triage-{suffix}"), str::to_owned);
        super::github_source::CreateSourceRequest::Named(name)
    };
    let prompt = format!(
        "このセッションの worktree 内で次の依頼を実行してください。リポジトリの規約に従い、作業が完了したら必ず MCP ツール `agent_complete`（失敗・中断時は `agent_fail`）を呼んで呼び出し元へ結果を報告してください。\n\n{brief}"
    );
    let (runtime, model) = new_agent_selector(payload.get("agent"))?;

    let credential = required_payload_string(payload, "_caller_credential")?;
    let pre_authorized_name = match &source_request {
        super::github_source::CreateSourceRequest::Named(name) => Some(name.as_str()),
        super::github_source::CreateSourceRequest::FromGitHub { explicit_name, .. } => {
            explicit_name.as_deref()
        }
    };
    let (workspace, caller, repository_root, parent_dispatch_run, creator_continuation) = {
        let agent_runtime = agent.lock().map_err(|_| SessionRuntimeError::Storage)?;
        let authenticated = agent_runtime
            .mcp_dispatch_context(credential)
            .ok_or(SessionRuntimeError::ScopeUnavailable)?;
        let sessions = bound
            .sessions()
            .lock()
            .map_err(|_| SessionRuntimeError::Storage)?;
        let workspace = sessions.workspace_id()?;
        if authenticated.workspace_id != workspace {
            return Err(SessionRuntimeError::ScopeUnavailable);
        }
        if let Some(name) = pre_authorized_name {
            sessions.authorize_create_or_reuse(name, &authenticated.caller)?;
        }
        (
            workspace,
            authenticated.caller,
            sessions.repository_root().to_path_buf(),
            authenticated.run_id,
            authenticated.continuation,
        )
    };
    let _delegation_permit = authorize_delegation(
        bound,
        agent,
        &caller,
        payload.get("role"),
        pre_authorized_name,
        Some(operation_id),
    )?;
    // Machine-local runtime/model policy belongs to the workspace root and is
    // not copied into managed worktrees. Decide every read-only refusal here;
    // `dispatch` still re-reads the same trusted root and stays the authority.
    agent
        .lock()
        .map_err(|_| SessionRuntimeError::Storage)?
        .preflight_dispatch(operation_id, &prompt, &runtime, &model, &repository_root)
        .map_err(|error| SessionRuntimeError::AgentFailure {
            code: error.code,
            message: error.message,
        })?;

    let caller_context = super::github_source::CreateCallerContext {
        parent_session_id: caller.session_id,
        creator_agent_id: Some(caller.agent_id),
        creator_continuation,
    };
    let (mut created, name, resolved_source) = match source_request {
        super::github_source::CreateSourceRequest::Named(name) => {
            let mut create_payload = serde_json::json!({
                "name": name,
                "role": payload.get("role").cloned(),
                "parent_session_id": caller.session_id,
                "creator_agent_id": caller.agent_id,
                "creator_continuation": creator_continuation,
            });
            if let Some(base_ref) = payload.get("base_ref").filter(|value| !value.is_null()) {
                create_payload["base_ref"] = base_ref.clone();
            }
            let created = perform_delegated_create(
                bound.sessions(),
                &SystemGit,
                operation_id,
                &create_payload,
            )
            .map_err(|error| {
                compensate_failed_delegated_initialize(
                    bound.sessions(),
                    teardown,
                    &caller,
                    &name,
                    operation_id,
                    error,
                )
            })?;
            (created, name, None)
        }
        super::github_source::CreateSourceRequest::FromGitHub {
            explicit_name,
            source,
        } => {
            let needs_derived_delegation_check = explicit_name.is_none();
            let last_name = std::cell::RefCell::new(explicit_name.clone());
            let authorize = |candidate: &str| {
                bound
                    .sessions()
                    .lock()
                    .map_err(|_| SessionRuntimeError::Storage)?
                    .authorize_create_or_reuse(candidate, &caller)?;
                if needs_derived_delegation_check {
                    let _ = authorize_delegation(
                        bound,
                        agent,
                        &caller,
                        payload.get("role"),
                        Some(candidate),
                        None,
                    )?;
                }
                *last_name.borrow_mut() = Some(candidate.to_owned());
                Ok(())
            };
            let outcome = super::github_source::perform_github_source_delegated_create(
                bound.sessions(),
                &SystemGit,
                &repository_root,
                super::github_source::GitHubCreateRequest {
                    operation_id,
                    payload,
                    explicit_name,
                    source: &source,
                    caller: caller_context,
                },
                &authorize,
            )
            .map_err(|error| {
                if let Some(candidate) = last_name.borrow().as_deref() {
                    compensate_failed_delegated_initialize(
                        bound.sessions(),
                        teardown,
                        &caller,
                        candidate,
                        operation_id,
                        error,
                    )
                } else {
                    error
                }
            })?;
            let effective_name = outcome.effective_name.ok_or(SessionRuntimeError::Storage)?;
            (outcome.reply, effective_name, outcome.resolved)
        }
    };
    let id = session_id_by_name(&created.body, &name).ok_or(SessionRuntimeError::Storage)?;
    if record_session_lineage(agent, workspace, &created.body, &name).is_err() {
        return Err(compensate_delegation(
            bound.sessions(),
            teardown,
            id,
            &name,
            operation_id,
            usagi_core::infrastructure::ipc::ProtocolError::new(
                usagi_core::infrastructure::ipc::ErrorCode::Unavailable,
                "session parentage is unavailable",
            ),
        ));
    }
    if let Some(resolved) = resolved_source.as_ref() {
        super::github_source::seed_session_memo(&repository_root, id, &resolved.initial_memo);
        created.body["source"] = super::github_source::source_summary_json(&resolved.metadata);
    }
    if let Some(sessions) = created
        .body
        .get_mut("sessions")
        .and_then(serde_json::Value::as_array_mut)
    {
        sessions.retain(|session| session.get("session_id") == Some(&serde_json::json!(id)));
    }
    let selected = DispatchAgentIntent::New { runtime, model };
    let scope = bound.scope_resolver();
    let dispatch_intent = DispatchIntent {
        workspace,
        session_name: name.clone(),
        caller,
        agent: selected,
        prompt,
    };
    let admission = dispatch_agent_after_preflight(
        agent,
        operation_id,
        &dispatch_intent,
        id,
        &scope,
        None,
        launch_context(
            usagi_core::domain::agent::AgentLaunchSource::Mcp,
            usagi_core::domain::agent::AgentLaunchEntry::SessionDelegateBrief,
            context.launch_client,
            Some(&dispatch_intent.caller),
            Some(parent_dispatch_run),
        ),
    );
    let admission = match admission {
        Ok(admission) => admission,
        Err(error) => {
            return Err(compensate_delegation(
                bound.sessions(),
                teardown,
                id,
                &name,
                operation_id,
                error,
            ));
        }
    };
    let agent_id = usagi_core::domain::id::OperationId::parse(&admission.operation_id)
        .ok()
        .and_then(|run_id| {
            agent
                .lock()
                .ok()?
                .dispatch_store()
                .run(run_id)
                .ok()
                .flatten()
                .map(|run| run.agent_id)
        });

    let mut body = serde_json::json!({
        "name": name,
        "session_id": id,
        "agent_id": agent_id,
        "created": created.body,
        "run_id": admission.operation_id,
        "terminal": admission.terminal,
        "completed": admission.completed,
    });
    if let Some(source) = created.body.get("source").cloned() {
        body["source"] = source;
    }
    Ok(body)
}

/// Compensates a delegated create only when its exact durable operation failed.
///
/// Setup is part of create, so a failed configured command happens before
/// dispatch but after the worktree exists. Matching the exact failed journal
/// entry keeps that deterministic failure inside delegation's existing atomic
/// rollback contract without risking an older same-name session on a
/// pre-effect error.
pub(in crate::runtime::daemon) fn compensate_failed_delegated_initialize(
    sessions: &SharedSessionRuntime,
    teardown: &TeardownSignal,
    caller: &usagi_core::domain::agent::CallerRef,
    name: &str,
    operation_id: &str,
    error: SessionRuntimeError,
) -> SessionRuntimeError {
    let failed_session_id = sessions.lock().ok().and_then(|runtime| {
        runtime
            .failed_delegated_initialize_id(operation_id, name, caller)
            .ok()
            .flatten()
    });
    let Some(session_id) = failed_session_id else {
        return error;
    };
    compensate_delegation(
        sessions,
        teardown,
        session_id,
        name,
        operation_id,
        usagi_core::infrastructure::ipc::ProtocolError::new(
            usagi_core::infrastructure::ipc::ErrorCode::InvalidArgument,
            error.safe_message(),
        ),
    )
}

/// Rolls a delegated create back, or reports why it must not be rolled back.
///
/// The teardown is admitted under a fresh operation identity because the
/// delegation's own identity already names the create it is compensating. Once
/// admitted it is durable: the daemon's teardown worker finishes it, and a
/// daemon that dies first resumes it from the `Deleting` record on the next
/// start.
#[coverage(off)] // coverage: reason=composition owner=daemon expires=2027-01-31 tests=a_failed_delegation_reports_its_reconcile_state_on_the_wire
pub(in crate::runtime::daemon) fn compensate_delegation(
    sessions: &SharedSessionRuntime,
    teardown: &TeardownSignal,
    session_id: usagi_core::domain::id::SessionId,
    name: &str,
    run_operation_id: &str,
    error: usagi_core::infrastructure::ipc::ProtocolError,
) -> SessionRuntimeError {
    use usagi_daemon::usecase::session_runtime::{DelegationFailure, DelegationReconcile};

    let reconcile = if error.code == usagi_core::infrastructure::ipc::ErrorCode::OwnershipUnknown {
        DelegationReconcile::Retained
    } else {
        match perform_compensating_remove(
            sessions,
            teardown,
            &usagi_core::domain::id::OperationId::new().to_string(),
            name,
        ) {
            // A session that is already gone needs no compensation: an earlier
            // attempt's teardown removed it, so nothing was left behind either
            // way.
            Ok(_) | Err(SessionRuntimeError::UnknownSession) => DelegationReconcile::Compensated,
            Err(_) => DelegationReconcile::CompensationFailed,
        }
    };
    SessionRuntimeError::Delegation(DelegationFailure {
        code: error.code,
        message: error.message,
        session_id,
        run_operation_id: run_operation_id.to_owned(),
        reconcile,
    })
}

/// Compensates delegated creates whose dispatch never became durable.
///
/// A delegation builds its worktree before it can dispatch into it, so a daemon
/// that died inside that window left an available session no caller owns and no
/// run points at. This runs before the daemon accepts connections, so no client
/// ever observes such a session, and it uses the same durable teardown a live
/// compensation does.
///
/// A reservation in the dispatch store — even one a restart already failed — is
/// not an orphan: that operation reached the dispatch side, which owns its
/// outcome. Only a create with nothing at all behind it is rolled back.
#[coverage(off)] // coverage: reason=composition owner=daemon expires=2027-01-31 tests=a_failed_delegation_reports_its_reconcile_state_on_the_wire
pub(in crate::runtime::daemon) fn reconcile_orphan_delegations(
    bound: &ConnectionWorkspace,
    dispatch: &DispatchStore,
    teardown: &TeardownSignal,
) -> usize {
    let Ok(candidates) = bound
        .sessions()
        .lock()
        .map_err(|_| ())
        .and_then(|sessions| sessions.delegated_sessions().map_err(|_| ()))
    else {
        return 0;
    };
    candidates
        .into_iter()
        .filter(|candidate| {
            matches!(dispatch.run(candidate.operation_id), Ok(None))
                && matches!(dispatch.admission(candidate.operation_id), Ok(None))
        })
        .filter(|candidate| {
            perform_compensating_remove(
                bound.sessions(),
                teardown,
                &usagi_core::domain::id::OperationId::new().to_string(),
                &candidate.name,
            )
            .is_ok()
        })
        .count()
}

/// Read-only audit projection. Session names are presentation metadata and never
/// replace stable runtime/creator identities for filtering or authorization.
fn named_agent_inventory(
    snapshot: &serde_json::Value,
    inventory: usagi_core::domain::agent::AgentInventory,
    visible: Option<&std::collections::BTreeSet<SessionId>>,
) -> serde_json::Value {
    let names = snapshot
        .get("sessions")
        .and_then(serde_json::Value::as_array);
    let rows = inventory
        .runtimes
        .into_iter()
        .filter(|item| {
            visible.is_none_or(|visible| {
                item.runtime
                    .session_id
                    .is_some_and(|id| visible.contains(&id))
            })
        })
        .map(|item| {
            let name = item
                .runtime
                .session_id
                .and_then(|id| {
                    names.and_then(|names| {
                        names.iter().find(|session| {
                            session.get("session_id") == Some(&serde_json::json!(id))
                        })
                    })
                })
                .and_then(|session| session.get("name"))
                .cloned();
            let mut row = serde_json::json!(item);
            row["session_name"] = name.unwrap_or(serde_json::Value::Null);
            row
        })
        .collect::<Vec<_>>();
    serde_json::json!({"workspace_id": inventory.workspace_id, "runtimes": rows})
}

pub(super) enum AgentDispatchRequest {
    Launch(String, usagi_core::infrastructure::ipc::AgentLaunchIntent),
    Inventory(WorkspaceId),
    WorkspaceObservation(WorkspaceId),
    Diagnose(
        WorkspaceId,
        Vec<usagi_core::domain::agent::AgentIntegrationRevision>,
    ),
    PlanRestart(
        Vec<usagi_core::domain::agent::AgentIntegrationRevision>,
        bool,
    ),
    Restart(
        WorkspaceId,
        Vec<usagi_core::domain::agent::AgentIntegrationRevision>,
        Vec<usagi_core::domain::id::AgentRuntimeRef>,
        bool,
    ),
    Resume(
        String,
        usagi_core::domain::agent::AgentResumeTarget,
        Option<String>,
    ),
    RepairResume(String, usagi_core::domain::agent::AgentResumeTarget, u32),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::runtime::daemon) enum SleepRequest {
    All,
    Named(String),
}

pub(in crate::runtime::daemon) fn parse_sleep_request(
    payload: &serde_json::Value,
    is_mcp_caller: bool,
) -> Result<SleepRequest, SessionRuntimeError> {
    let all = match payload.get("all") {
        None | Some(serde_json::Value::Null) => false,
        Some(serde_json::Value::Bool(value)) => *value,
        Some(_) => return Err(SessionRuntimeError::InvalidRequest),
    };
    if all {
        if is_mcp_caller {
            return Err(SessionRuntimeError::PermissionDenied);
        }
        if let Some(value) = payload.get("name")
            && !value.is_null()
        {
            return Err(SessionRuntimeError::InvalidRequest);
        }
        return Ok(SleepRequest::All);
    }
    let name = payload
        .get("name")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or(SessionRuntimeError::InvalidRequest)?;
    Ok(SleepRequest::Named(name.to_owned()))
}

pub(in crate::runtime::daemon) fn parse_keep_alive_request(
    payload: &serde_json::Value,
    is_mcp_caller: bool,
) -> Result<(String, bool), SessionRuntimeError> {
    if is_mcp_caller {
        return Err(SessionRuntimeError::PermissionDenied);
    }
    let name = payload
        .get("name")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or(SessionRuntimeError::InvalidRequest)?;
    let keep_alive = payload
        .get("keep_alive")
        .and_then(serde_json::Value::as_bool)
        .ok_or(SessionRuntimeError::InvalidRequest)?;
    Ok((name.to_owned(), keep_alive))
}

fn delivery_error(error: usagi_core::infrastructure::ipc::ProtocolError) -> SessionRuntimeError {
    SessionRuntimeError::Delivery(error.message)
}

pub(in crate::runtime::daemon) fn sleep_all_sessions(
    sessions: &std::sync::Mutex<usagi_daemon::usecase::session_runtime::SessionRuntime>,
    agent: &SharedAgentRuntime,
) -> Result<(usize, usize, usize), SessionRuntimeError> {
    // Match canonical lock order (`Agent -> session scope`) and keep the
    // session lock held across candidate selection and sleep so a concurrent
    // `keep_alive` toggle cannot race between them.
    let mut guard = agent
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let session_guard = sessions
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let candidates = session_guard.sleepable_sessions()?;
    let mut candidate_ids = Vec::with_capacity(candidates.len());
    for (id, _) in candidates {
        candidate_ids.push(id);
    }
    guard.sleep_sessions(&candidate_ids).map_err(delivery_error)
}

pub(in crate::runtime::daemon) fn sleep_single_session(
    agent: &SharedAgentRuntime,
    id: usagi_core::domain::id::SessionId,
) -> Result<usize, SessionRuntimeError> {
    let mut guard = agent
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    guard.sleep_session(id).map_err(delivery_error)
}

pub(in crate::runtime::daemon) fn set_session_keep_alive(
    sessions: &std::sync::Mutex<usagi_daemon::usecase::session_runtime::SessionRuntime>,
    id: usagi_core::domain::id::SessionId,
    keep_alive: bool,
) -> Result<(), SessionRuntimeError> {
    sessions
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .set_keep_alive(id, keep_alive)?;
    Ok(())
}

#[cfg(test)]
mod provenance_tests {
    use super::*;
    use std::collections::BTreeSet;
    use usagi_core::domain::agent::{
        AgentInventory, AgentRuntimeInventoryItem, AgentRuntimeInventoryState,
    };
    use usagi_core::domain::id::{
        AgentContinuationRef, AgentRuntimeId, AgentRuntimeRef, DaemonGeneration, TerminalId,
        TerminalRef, WorktreeId,
    };

    #[test]
    fn audit_inventory_names_sessions_and_keeps_authority_filters() {
        let workspace = WorkspaceId::new();
        let session = SessionId::new();
        let foreign = SessionId::new();
        let operation = usagi_core::domain::id::OperationId::new();
        let agent = usagi_core::domain::id::AgentId::new();
        let item = |session_id| {
            let terminal = TerminalRef {
                daemon_generation: DaemonGeneration::new(),
                terminal_id: TerminalId::new(),
                workspace_id: workspace,
                session_id,
                worktree_id: WorktreeId::new(),
            };
            AgentRuntimeInventoryItem {
                operation_id: Some(operation),
                agent_id: Some(agent),
                runtime: AgentRuntimeRef::new(AgentRuntimeId::new(), terminal, session_id).unwrap(),
                continuation: AgentContinuationRef::new(),
                state: AgentRuntimeInventoryState::Live,
                resumed_from: None,
                launch_provenance: None,
            }
        };
        let inventory = AgentInventory {
            workspace_id: workspace,
            runtimes: vec![item(None), item(Some(session)), item(Some(foreign))],
            resumable: Vec::new(),
        };
        let snapshot = serde_json::json!({"sessions":[{"session_id":session,"name":"working"},{"session_id":foreign,"name":"other"}]});
        let all = named_agent_inventory(&snapshot, inventory.clone(), None);
        assert_eq!(all["runtimes"].as_array().unwrap().len(), 3);
        assert_eq!(all["runtimes"][0]["session_name"], serde_json::Value::Null);
        assert_eq!(all["runtimes"][1]["session_name"], "working");
        assert_eq!(
            all["runtimes"][1]["operation_id"],
            serde_json::json!(operation)
        );
        assert_eq!(all["runtimes"][1]["agent_id"], serde_json::json!(agent));
        assert!(all["runtimes"][1]["launch_provenance"].is_null());
        let owned = BTreeSet::from([session]);
        let limited = named_agent_inventory(&snapshot, inventory.clone(), Some(&owned));
        assert_eq!(limited["runtimes"].as_array().unwrap().len(), 1);
        assert_eq!(limited["runtimes"][0]["session_name"], "working");
        let unnamed = named_agent_inventory(&serde_json::json!({}), inventory.clone(), None);
        assert!(
            unnamed["runtimes"]
                .as_array()
                .unwrap()
                .iter()
                .all(|row| row["session_name"].is_null())
        );
        let missing_name = named_agent_inventory(
            &serde_json::json!({"sessions":[{"session_id":session}]}),
            inventory,
            None,
        );
        assert!(
            missing_name["runtimes"]
                .as_array()
                .unwrap()
                .iter()
                .all(|row| row["session_name"].is_null())
        );
    }

    #[test]
    fn sleep_and_keep_alive_request_parsers_validate_payloads_and_mcp_boundaries() {
        assert_eq!(
            parse_sleep_request(&serde_json::json!({"name": "alpha"}), false),
            Ok(SleepRequest::Named("alpha".into()))
        );
        assert_eq!(
            parse_sleep_request(&serde_json::json!({"all": false, "name": "alpha"}), false),
            Ok(SleepRequest::Named("alpha".into()))
        );
        assert_eq!(
            parse_sleep_request(&serde_json::json!({"all": null, "name": "alpha"}), false),
            Ok(SleepRequest::Named("alpha".into()))
        );
        assert_eq!(
            parse_sleep_request(&serde_json::json!({"all": true}), false),
            Ok(SleepRequest::All)
        );
        assert_eq!(
            parse_sleep_request(&serde_json::json!({"all": true, "name": null}), false),
            Ok(SleepRequest::All)
        );
        assert_eq!(
            parse_sleep_request(&serde_json::json!({"all": true}), true),
            Err(SessionRuntimeError::PermissionDenied)
        );
        assert_eq!(
            parse_sleep_request(&serde_json::json!({"all": true, "name": "alpha"}), false),
            Err(SessionRuntimeError::InvalidRequest)
        );
        assert_eq!(
            parse_sleep_request(&serde_json::json!({"all": "yes"}), false),
            Err(SessionRuntimeError::InvalidRequest)
        );
        assert_eq!(
            parse_sleep_request(&serde_json::json!({}), false),
            Err(SessionRuntimeError::InvalidRequest)
        );

        assert_eq!(
            parse_keep_alive_request(
                &serde_json::json!({"name": "alpha", "keep_alive": true}),
                false
            ),
            Ok(("alpha".into(), true))
        );
        assert_eq!(
            parse_keep_alive_request(
                &serde_json::json!({"name": "alpha", "keep_alive": false}),
                false
            ),
            Ok(("alpha".into(), false))
        );
        assert_eq!(
            parse_keep_alive_request(
                &serde_json::json!({"name": "alpha", "keep_alive": true}),
                true
            ),
            Err(SessionRuntimeError::PermissionDenied)
        );
        assert_eq!(
            parse_keep_alive_request(&serde_json::json!({"name": "alpha"}), false),
            Err(SessionRuntimeError::InvalidRequest)
        );
        assert_eq!(
            parse_keep_alive_request(&serde_json::json!({"keep_alive": true}), false),
            Err(SessionRuntimeError::InvalidRequest)
        );
    }
}
