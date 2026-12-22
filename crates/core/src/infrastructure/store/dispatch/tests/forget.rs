use super::*;
use crate::domain::attention::PrimaryResult;
use crate::infrastructure::persistence::json_file::{AtomicWriteStage, fail_next_atomic_write};

fn populate(store: &DispatchStore, workspace: WorkspaceId, session: SessionId) -> CallerRef {
    let worker = register_agent(store, workspace, session).unwrap();
    let root = store
        .upsert_agent_by_runtime_model(
            workspace,
            None,
            worker.runtime.clone(),
            worker.model.clone(),
        )
        .unwrap();
    let caller = CallerRef {
        agent_id: root.agent_id,
        session_id: None,
    };
    let run_id = OperationId::new();
    let binding = DispatchBinding {
        run_id,
        caller: caller.clone(),
        worker: WorkerRef {
            agent_id: worker.agent_id,
            session_id: Some(session),
        },
    };
    store
        .reserve_admission_for_workspace(
            workspace,
            worker.clone(),
            DispatchRun {
                run_id,
                agent_id: worker.agent_id,
                prompt: "push".into(),
                started_at: now(),
                ended_at: None,
                status: RunStatus::Running,
            },
            binding.clone(),
            AgentAdmissionReservation {
                operation_id: run_id,
                semantic_key: "intent".into(),
                credential_provenance: CredentialProvenance::DaemonMintedEphemeral,
            },
        )
        .unwrap();
    let mut registry = store.load_registry().unwrap();
    registry
        .results
        .insert(run_id, PrimaryResult::Artifact("output".into()));
    registry.prompts.push(QueuedPrompt {
        session_id: Some(session),
        prompt: "superseded".into(),
        queued_at: now(),
        caller: None,
    });
    json_file::write_atomic(&store.dir, &store.registry_path(), &registry).unwrap();
    let mut sidecar = store.load_workspace_registry().unwrap();
    sidecar.prompts.push(WorkspacePrompt {
        workspace_id: workspace,
        prompt: "queued".into(),
        queued_at: now(),
        session_id: Some(session),
        caller: Some(caller.clone()),
        operation_id: Some(run_id),
    });
    record_lineage(&mut sidecar, workspace, session, None).unwrap();
    sidecar.delegation_reservations.push(DelegationReservation {
        workspace,
        operation: OperationId::new(),
        parent: Some(session),
    });
    json_file::write_atomic(&store.dir, &store.workspace_registry_path(), &sidecar).unwrap();
    for receiver in [
        &caller,
        &CallerRef {
            agent_id: worker.agent_id,
            session_id: Some(session),
        },
    ] {
        store
            .append_inbox(receiver, message(run_id, binding.worker.clone()))
            .unwrap();
        store
            .ack_inbox(receiver, InboxCursor { next_sequence: 2 })
            .unwrap();
    }
    caller
}

#[test]
fn forget_workspace_removes_owned_state_and_keeps_foreign_and_unclaimed_records() {
    let temp = tempfile::tempdir().unwrap();
    let store = DispatchStore::new(temp.path());
    let other_session = SessionId::new();
    let other = populate(&store, WorkspaceId::new(), other_session);
    let mut preserved = store.load_registry().unwrap();
    let mut unowned = agent(SessionId::new(), AgentId::new());
    unowned.session_id = None;
    preserved.agents.push(unowned);
    preserved.prompts.push(QueuedPrompt {
        session_id: None,
        prompt: "unclaimed".into(),
        queued_at: now(),
        caller: None,
    });
    json_file::write_atomic(&store.dir, &store.registry_path(), &preserved).unwrap();
    let preserved_sidecar = store.load_workspace_registry().unwrap();
    let workspace = WorkspaceId::new();
    let session = SessionId::new();
    let caller = populate(&store, workspace, session);
    let mut registry = store.load_registry().unwrap();
    registry.agents.push(agent(session, AgentId::new()));
    json_file::write_atomic(&store.dir, &store.registry_path(), &registry).unwrap();
    let sessions = BTreeSet::from([session]);
    for _ in 0..2 {
        store.forget_workspace(workspace, &sessions).unwrap();
        assert_eq!(store.load_registry().unwrap(), preserved);
        assert_eq!(store.load_workspace_registry().unwrap(), preserved_sidecar);
        assert!(!store.dir.join(INBOX_DIR).join(session.as_str()).exists());
        assert!(
            store
                .dir
                .join(INBOX_DIR)
                .join(other_session.as_str())
                .is_dir()
        );
        assert!(!store.inbox_path(&caller).exists());
        assert!(!store.inbox_ack_path(&caller).exists());
        assert!(!store.inbox_index_path(&caller).exists());
        assert!(store.inbox_path(&other).is_file());
        assert!(store.inbox_index_path(&other).is_file());
        assert!(store.inbox_ack_path(&other).is_file());
    }
}

#[test]
fn forget_workspace_keeps_identity_until_shared_updates_succeed() {
    let temp = tempfile::tempdir().unwrap();
    let store = DispatchStore::new(temp.path());
    let workspace = WorkspaceId::new();
    let session = SessionId::new();
    let caller = populate(&store, workspace, session);
    let sessions = BTreeSet::from([session]);
    for path in [store.registry_path(), store.workspace_registry_path()] {
        fail_next_atomic_write(&path, AtomicWriteStage::Rename);
        assert!(store.forget_workspace(workspace, &sessions).is_err());
        assert_eq!(
            store.workspace_for_agent(caller.agent_id).unwrap(),
            Some(workspace)
        );
    }
    store.forget_workspace(workspace, &sessions).unwrap();
    assert_eq!(store.load_registry().unwrap(), Registry::default());
    assert_eq!(
        store.load_workspace_registry().unwrap(),
        WorkspaceRegistry::default()
    );
}

#[test]
fn forget_workspace_refuses_conflicting_identity_and_corruption_before_cleanup() {
    let temp = tempfile::tempdir().unwrap();
    let store = DispatchStore::new(temp.path());
    let workspace = WorkspaceId::new();
    let session = SessionId::new();
    let caller = populate(&store, workspace, session);
    let sessions = BTreeSet::from([session]);
    let other = WorkspaceId::new();
    assert!(store.forget_workspace(other, &sessions).is_err());
    let before = fs::read(store.registry_path()).unwrap();
    fs::write(store.workspace_registry_path(), "{").unwrap();
    assert!(store.forget_workspace(workspace, &sessions).is_err());
    assert_eq!(fs::read(store.registry_path()).unwrap(), before);
    assert!(store.inbox_path(&caller).is_file());
}

#[test]
fn forget_workspace_refuses_redirected_registry_inboxes_and_unrelated_files() {
    use std::os::unix::fs::symlink;
    let temp = tempfile::tempdir().unwrap();
    let store = DispatchStore::new(temp.path());
    let workspace = WorkspaceId::new();
    let session = SessionId::new();
    let caller = populate(&store, workspace, session);
    let sessions = BTreeSet::from([session]);
    let before = fs::read(store.registry_path()).unwrap();
    let session_dir = store.dir.join(INBOX_DIR).join(session.as_str());
    let outside = temp.path().join("outside");
    for path in [
        store.registry_path(),
        store.workspace_registry_path(),
        store.dir.join(INBOX_DIR),
        session_dir.clone(),
        store.inbox_ack_path(&caller),
    ] {
        fs::rename(&path, &outside).unwrap();
        symlink(&outside, &path).unwrap();
        assert!(store.forget_workspace(workspace, &sessions).is_err());
        fs::remove_file(&path).unwrap();
        fs::rename(&outside, path).unwrap();
        assert_eq!(fs::read(store.registry_path()).unwrap(), before);
        assert!(store.inbox_path(&caller).is_file());
    }
    let misplaced = session_dir.join(format!("{}.jsonl", caller.agent_id.as_str()));
    fs::write(&misplaced, "wrong session").unwrap();
    assert!(store.forget_workspace(workspace, &sessions).is_err());
    assert!(misplaced.is_file());
    fs::remove_file(misplaced).unwrap();
    let unrelated = session_dir.join("unrelated.txt");
    fs::write(&unrelated, "keep").unwrap();
    assert!(store.forget_workspace(workspace, &sessions).is_err());
    assert_eq!(fs::read_to_string(unrelated).unwrap(), "keep");
    assert!(store.inbox_path(&caller).is_file());
}

#[test]
fn forget_workspace_removes_retired_agent_files_only_and_preserves_unknown_fields() {
    let temp = tempfile::tempdir().unwrap();
    let store = DispatchStore::new(temp.path());
    let workspace = WorkspaceId::new();
    let retired = SessionId::new();
    let caller = populate(&store, workspace, retired);
    let mut registry = store.load_registry().unwrap();
    registry.agents[0].current_run = Some(registry.runs[0].run_id);
    registry.prompts.clear();
    registry.prompts.push(QueuedPrompt {
        session_id: None,
        prompt: "delegated".into(),
        queued_at: now(),
        caller: Some(caller),
    });
    registry
        .agents
        .push(agent(SessionId::new(), AgentId::new()));
    let mut raw = serde_json::to_value(&registry).unwrap();
    raw["agents"][2]["newer"] = serde_json::json!({"preserve":true});
    raw["extension"] = serde_json::json!(true);
    json_file::write_atomic(&store.dir, &store.registry_path(), &raw).unwrap();
    let shared = store.dir.join(INBOX_DIR).join(retired.as_str());
    fs::write(shared.join("keep.txt"), "keep").unwrap();
    store.forget_workspace(workspace, &BTreeSet::new()).unwrap();
    assert_eq!(fs::read_dir(&shared).unwrap().count(), 1);
    assert_eq!(fs::read_to_string(shared.join("keep.txt")).unwrap(), "keep");
    let after: serde_json::Value = json_file::read(&store.registry_path()).unwrap().unwrap();
    assert_eq!(after["agents"], serde_json::json!([raw["agents"][2]]));
    assert_eq!(after["extension"], true);
    assert_eq!(
        store.load_registry().unwrap().prompts,
        [] as [QueuedPrompt; 0]
    );
}

#[test]
fn forget_workspace_handles_absence_and_rejects_cross_workspace_references() {
    let temp = tempfile::tempdir().unwrap();
    let store = DispatchStore::new(temp.path().join("daemon"));
    let workspace = WorkspaceId::new();
    let session = SessionId::new();
    let sessions = BTreeSet::from([session]);
    store.forget_workspace(workspace, &sessions).unwrap();
    assert!(!store.dir.exists());
    fs::create_dir(&store.dir).unwrap();
    store.forget_workspace(workspace, &sessions).unwrap();
    assert!(!store.registry_path().exists());
    assert!(!store.workspace_registry_path().exists());

    let caller = populate(&store, workspace, session);
    let other = populate(&store, WorkspaceId::new(), SessionId::new());
    let original = store.load_registry().unwrap();
    let mut conflict = original.clone();
    conflict.bindings[0].caller = other.clone();
    let mut wrong_session = original.clone();
    wrong_session.bindings[0].caller.session_id = Some(session);
    let mut reused_run = original;
    reused_run.runs[1].run_id = reused_run.runs[0].run_id;
    for invalid in [conflict, wrong_session, reused_run] {
        json_file::write_atomic(&store.dir, &store.registry_path(), &invalid).unwrap();
        assert!(store.forget_workspace(workspace, &sessions).is_err());
        assert_eq!(store.load_registry().unwrap(), invalid);
        assert!(store.inbox_path(&caller).is_file());
        assert!(store.inbox_path(&other).is_file());
    }
}

#[test]
fn forget_workspace_refuses_linked_or_oversized_state_without_pruning_survivors() {
    let temp = tempfile::tempdir().unwrap();
    let mut store = DispatchStore::new(temp.path());
    let workspace = WorkspaceId::new();
    let session = SessionId::new();
    let sessions = BTreeSet::from([session]);
    let mut registry = Registry::default();
    // The surviving rows alone exceed the compact original's budget when
    // pretty-printed. A removal must not drop any of them to make room.
    for _ in 0..8 {
        registry
            .agents
            .push(agent(SessionId::new(), AgentId::new()));
    }
    registry.agents.push(agent(session, AgentId::new()));
    let compact = serde_json::to_vec(&registry).unwrap();
    let path = store.registry_path();
    fs::write(&path, &compact).unwrap();
    let alias = temp.path().join("alias");
    fs::hard_link(&path, &alias).unwrap();
    let error = store.forget_workspace(workspace, &sessions).unwrap_err();
    assert!(error.to_string().contains("unsafe dispatch registry"));
    fs::remove_file(alias).unwrap();
    let length = compact.len() as u64;
    for (limit, reason) in [(length - 1, "byte limit"), (length, "capacity")] {
        store.limits.registry_bytes = limit;
        let error = store.forget_workspace(workspace, &sessions).unwrap_err();
        assert!(error.to_string().contains(reason), "{error}");
        assert_eq!(fs::read(&path).unwrap(), compact);
    }
}

#[test]
fn forget_workspace_checks_orphan_inbox_ownership_and_accepts_legacy_missing_results() {
    let temp = tempfile::tempdir().unwrap();
    let store = DispatchStore::new(temp.path());
    let workspace = WorkspaceId::new();
    let (session, caller_id, caller) = ids();
    let sessions = BTreeSet::from([session]);
    let run = OperationId::new();
    let worker = WorkerRef {
        agent_id: AgentId::new(),
        session_id: Some(session),
    };
    let registry = Registry {
        agents: vec![Agent {
            current_run: Some(run),
            ..agent(session, worker.agent_id)
        }],
        ..Registry::default()
    };
    json_file::write_atomic(&store.dir, &store.registry_path(), &registry).unwrap();
    store
        .queue_prompt(workspace, Some(session), "push".into(), now())
        .unwrap();
    store.append_inbox(&caller, message(run, worker)).unwrap();

    let original = store.load_workspace_registry().unwrap();
    let mut foreign = original.clone();
    foreign
        .agent_workspaces
        .insert(caller_id, WorkspaceId::new());
    let path = store.workspace_registry_path();
    json_file::write_atomic(&store.dir, &path, &foreign).unwrap();
    let error = store.forget_workspace(workspace, &sessions).unwrap_err();
    assert!(error.to_string().contains("foreign agent"));
    assert_eq!(store.load_registry().unwrap(), registry);
    assert!(store.inbox_path(&caller).is_file());

    // With no contradictory owner, the verified session identifies a legacy
    // inbox even when the caller has no surviving registry entry.
    json_file::write_atomic(&store.dir, &path, &original).unwrap();
    store.forget_workspace(workspace, &sessions).unwrap();
    assert!(!store.inbox_path(&caller).exists());
    assert_eq!(store.load_registry().unwrap(), Registry::default());
    assert_eq!(
        store.load_workspace_registry().unwrap(),
        WorkspaceRegistry::default()
    );
}
