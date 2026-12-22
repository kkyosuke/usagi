use super::*;
use chrono::Utc;
use std::os::unix::fs::symlink;
use usagi_core::{
    domain::{
        id::{CompletionFence, SessionId, WorktreeId},
        pr_inventory::PrInventory,
        session_lifecycle::ManagedSession,
        terminal_launch::{
            DurableTerminalLaunchSnapshot, TerminalLaunchRequest, TerminalLaunchScope,
            TerminalProfileId,
        },
        terminal_visibility::TerminalVisibility,
    },
    infrastructure::store::pr_inventory::PrInventoryStoreSnapshot,
};
use usagi_daemon::usecase::{
    generic_terminal::{DurableTerminalRecord, TerminalStoreSnapshot},
    resources::{
        CasFile,
        allocator::CapacityPolicy,
        identity::{ChildIdentity, IDENTITY_SOURCE_OS},
        shard::InFlightCommand,
    },
    terminal::TerminalRuntimeState,
};

fn lifecycle() -> WorkspaceLifecycleState {
    let mut state = WorkspaceLifecycleState::new(WorkspaceId::new(), Utc::now());
    state
        .sessions
        .push(ManagedSession::adopt_available("push".into(), Utc::now()));
    state
}

fn terminal(owner: DaemonGeneration, workspace: WorkspaceId) -> TerminalRef {
    TerminalRef {
        daemon_generation: owner,
        terminal_id: TerminalId::new(),
        workspace_id: workspace,
        session_id: None,
        worktree_id: WorktreeId::new(),
    }
}

fn record(resource: &TerminalRef, operation: OperationId) -> DurableTerminalRecord {
    let scope = TerminalLaunchScope {
        workspace_id: resource.workspace_id,
        session_id: resource.session_id,
        worktree_id: resource.worktree_id,
    };
    let launch = DurableTerminalLaunchSnapshot::new(
        TerminalLaunchRequest {
            profile_id: TerminalProfileId::new("login-shell").unwrap(),
            scope,
        },
        1,
        "sh",
        vec![],
        "/fixture".into(),
        [],
    )
    .unwrap();
    DurableTerminalRecord {
        terminal: resource.clone(),
        operation: CompletionFence {
            workspace_id: resource.workspace_id,
            session_id: resource.session_id,
            operation_id: operation,
            owner_daemon_generation: resource.daemon_generation,
            lifecycle_attempt: 1,
            execution_attempt: 1,
            expected_revision: 0,
        },
        launch,
        state: TerminalRuntimeState::Exited,
        process: None,
        launch_digest: None,
        continuation: None,
        resume_source: None,
        resumed_from: None,
        superseded_by: None,
        screen_checkpoint: None,
    }
}

fn put(file: &dyn CasFile, value: &impl serde::Serialize) {
    let bytes = serde_json::to_string(value).unwrap();
    let current = file.read().unwrap();
    assert!(file.compare_and_write(current.as_deref(), &bytes).unwrap());
}

fn reserve(allocator: &mut AllocatorDocument, resource: &TerminalRef, operation: OperationId) {
    allocator
        .reserve(
            &operation,
            "private launch intent",
            ResourceKind::Terminal,
            resource.daemon_generation,
            resource,
            CapacityPolicy::new(4, 4),
        )
        .unwrap();
}

#[test]
fn forget_workspace_retires_only_final_project_records_and_preserves_replay_fences() {
    let data = tempfile::tempdir().unwrap();
    let archive = ShardArchiveFiles::new(data.path()).unwrap();
    let owner = DaemonGeneration::new();
    let target = lifecycle();
    let mut session = terminal(owner, target.workspace_id);
    session.session_id = Some(target.sessions[0].session_id);
    let root = terminal(owner, target.workspace_id);
    let other = terminal(owner, WorkspaceId::new());
    let operation = OperationId::new();
    let sibling_operation = OperationId::new();
    let mut shard = ShardDocument::empty(owner);
    let mut allocator = AllocatorDocument::default();
    for (resource, op) in [(&session, operation), (&other, sibling_operation)] {
        reserve(&mut allocator, resource, op);
        shard
            .reserve(
                &op,
                "private launch intent",
                ResourceKind::Terminal,
                resource,
            )
            .unwrap();
    }
    let payload = serde_json::to_string(&record(&session, operation)).unwrap();
    shard.set_payload(&session, &payload).unwrap();
    shard.commit_exit(&session, Some(0)).unwrap();
    allocator.mark_spawned(&operation, 1).unwrap();
    allocator
        .consume_exit(owner, &session, shard.event_sequence)
        .unwrap();
    let retained = shard.resource(&other).unwrap().clone();
    let retained_claim = allocator.claim(&other).unwrap().clone();
    let file = archive.shard(owner).unwrap();
    let allocations = AllocatorFile::new(data.path()).unwrap();
    put(file.as_ref(), &shard);
    put(&allocations, &allocator);

    let dir = data.path().join("daemon");
    let screens = dir.join("screens");
    let visibility = dir.join(VISIBILITY_FILE_NAME);
    let mut rows = vec![];
    for resource in [&root, &session, &other] {
        let path = screens.join(resource.terminal_id.as_str());
        fs::create_dir_all(&path).unwrap();
        fs::write(path.join("screen.json"), "checkpoint").unwrap();
        rows.push(TerminalVisibilityRecord {
            terminal: resource.clone(),
            visibility: TerminalVisibility::unobserved(),
        });
    }
    json_file::write_atomic(&dir, &visibility, &rows).unwrap();
    let prs = PrInventoryStore::new(&dir);
    let mut inventory = PrInventoryStoreSnapshot::default();
    let sibling_session = SessionId::new();
    for session in [target.sessions[0].session_id, sibling_session] {
        inventory.sessions.insert(session, PrInventory::default());
    }
    prs.save(&inventory).unwrap();
    let notifications = dir.join("desktop-notifications.json");
    let removed_key = format!("{}:decision:retired", target.workspace_id);
    let kept_key = format!("{}:pr:kept", other.workspace_id);
    let ledger =
        serde_json::json!({"version":1,"subjects":{&removed_key:"Decision",&kept_key:"Quiet"}});
    json_file::write_atomic(&dir, &notifications, &ledger).unwrap();

    for _ in 0..2 {
        purge(data.path(), &target).unwrap();
        let after: ShardDocument = serde_json::from_str(&file.read().unwrap().unwrap()).unwrap();
        assert_eq!(after.resources, std::slice::from_ref(&retained));
        assert_eq!(after.outbox, []);
        assert_eq!(after.revision, 1);
        let after: AllocatorDocument =
            serde_json::from_str(&allocations.read().unwrap().unwrap()).unwrap();
        assert_eq!(after.claims, std::slice::from_ref(&retained_claim));
        assert_eq!(after.consumed, []);
        assert!(after.is_expired(&operation));
        assert_eq!(after.tombstone(&operation).unwrap().digest, "");
        assert_eq!(after.revision, 1);
        let visible: Vec<TerminalVisibilityRecord> = json_file::read(&visibility).unwrap().unwrap();
        assert_eq!(visible, rows[2..]);
        assert!(!screens.join(session.terminal_id.as_str()).exists());
        assert!(!screens.join(root.terminal_id.as_str()).exists());
        assert!(
            screens
                .join(other.terminal_id.as_str())
                .join("screen.json")
                .exists()
        );
        let remaining = prs.load().unwrap().sessions;
        assert_eq!(remaining.len(), 1);
        assert!(remaining.contains_key(&sibling_session));
        let ledger: serde_json::Value = json_file::read(&notifications).unwrap().unwrap();
        assert_eq!(ledger["subjects"], serde_json::json!({&kept_key:"Quiet"}));
    }
}

#[test]
fn forget_workspace_preflights_every_shard_before_any_cleanup() {
    let data = tempfile::tempdir().unwrap();
    let archive = ShardArchiveFiles::new(data.path()).unwrap();
    let target = lifecycle();
    let older = DaemonGeneration::new();
    let old_file = archive.shard(older).unwrap();
    let old = terminal(older, target.workspace_id);
    let mut retired = ShardDocument::empty(older);
    retired
        .reserve(&OperationId::new(), "old", ResourceKind::Agent, &old)
        .unwrap();
    retired.commit_exit(&old, None).unwrap();
    put(old_file.as_ref(), &retired);
    let before = old_file.read().unwrap();

    let owner = DaemonGeneration::new();
    let file = archive.shard(owner).unwrap();
    let resource = terminal(owner, target.workspace_id);
    let operation = OperationId::new();
    let mut shard = ShardDocument::empty(owner);
    shard
        .reserve(&operation, "current", ResourceKind::Terminal, &resource)
        .unwrap();
    let blocked = |shard: &ShardDocument| {
        put(file.as_ref(), shard);
        assert!(purge(data.path(), &target).is_err());
        assert_eq!(old_file.read().unwrap(), before);
    };
    blocked(&shard);
    let mut unknown = shard.clone();
    unknown.mark_ownership_unknown(&resource).unwrap();
    blocked(&unknown);
    shard
        .record_spawn(
            &resource,
            &ChildIdentity {
                pid: 123,
                process_group: 123,
                source: IDENTITY_SOURCE_OS.into(),
                start_identity: "fixture".into(),
            },
        )
        .unwrap();
    blocked(&shard);
    shard.commit_exit(&resource, None).unwrap();
    shard.in_flight.push(InFlightCommand {
        resource: resource.clone(),
        command: OperationId::new(),
    });
    blocked(&shard);
    shard.in_flight.clear();
    let mut live = record(&resource, operation);
    live.state = TerminalRuntimeState::Running;
    shard
        .set_payload(&resource, &serde_json::to_string(&live).unwrap())
        .unwrap();
    blocked(&shard);
    shard.resources[0].kind = ResourceKind::Agent;
    blocked(&shard);
    shard.resources[0].payload = None;
    shard.revision = u64::MAX;
    blocked(&shard);
    shard.revision = 0;
    let mut allocator = AllocatorDocument::default();
    reserve(&mut allocator, &resource, operation);
    let allocations = AllocatorFile::new(data.path()).unwrap();
    put(&allocations, &allocator);
    blocked(&shard);
    shard.outbox.clear();
    blocked(&shard);
    allocator.mark_spawned(&operation, 2).unwrap();
    put(&allocations, &allocator);
    blocked(&shard);
    allocator.consume_exit(owner, &resource, 1).unwrap();
    allocator.revision = u64::MAX;
    put(&allocations, &allocator);
    blocked(&shard);
}

#[test]
fn forget_workspace_refuses_legacy_conflicting_or_indirect_ownership() {
    let data = tempfile::tempdir().unwrap();
    let archive = ShardArchiveFiles::new(data.path()).unwrap();
    let dir = data.path().join("daemon");
    let state = lifecycle();
    let owner = DaemonGeneration::new();
    let operation = OperationId::new();
    let target = terminal(owner, state.workspace_id);
    let sibling = terminal(owner, WorkspaceId::new());
    let legacy = dir.join("terminals.json");
    let mut snapshot = TerminalStoreSnapshot::default();
    snapshot.records.push(record(&target, operation));
    json_file::write_atomic(&dir, &legacy, &snapshot).unwrap();
    assert!(purge(data.path(), &state).is_err());
    snapshot.records = vec![record(&sibling, OperationId::new())];
    json_file::write_atomic(&dir, &legacy, &snapshot).unwrap();
    let link = dir.join("pr-inventory.json");
    symlink(&legacy, &link).unwrap();
    assert!(purge(data.path(), &state).is_err());
    fs::remove_file(link).unwrap();

    let file = archive.shard(owner).unwrap();
    let mut shard = ShardDocument::empty(owner);
    shard
        .reserve(&operation, "first", ResourceKind::Terminal, &target)
        .unwrap();
    shard.commit_exit(&target, None).unwrap();
    shard
        .reserve(&operation, "second", ResourceKind::Terminal, &sibling)
        .unwrap();
    put(file.as_ref(), &shard);
    assert!(purge(data.path(), &state).is_err());
    shard.resources[1].operation = OperationId::new();
    put(file.as_ref(), &shard);
    let conflict = TerminalRef {
        workspace_id: target.workspace_id,
        ..sibling
    };
    let visibility = dir.join(VISIBILITY_FILE_NAME);
    let row = TerminalVisibilityRecord {
        terminal: conflict,
        visibility: TerminalVisibility::unobserved(),
    };
    json_file::write_atomic(&dir, &visibility, &[row]).unwrap();
    assert!(purge(data.path(), &state).is_err());
    fs::remove_file(visibility).unwrap();
    let screens = dir.join("screens");
    symlink(data.path(), &screens).unwrap();
    assert!(purge(data.path(), &state).is_err());
    fs::remove_file(screens).unwrap();
    purge(data.path(), &state).unwrap();
    assert_eq!(
        json_file::read::<TerminalStoreSnapshot>(&legacy)
            .unwrap()
            .unwrap(),
        snapshot
    );
}

#[test]
fn forget_workspace_refuses_a_shard_stored_under_another_generation() {
    let data = tempfile::tempdir().unwrap();
    let archive = ShardArchiveFiles::new(data.path()).unwrap();
    let file = archive.shard(DaemonGeneration::new()).unwrap();
    let owner = DaemonGeneration::new();
    let state = lifecycle();
    let resource = terminal(owner, state.workspace_id);
    let mut shard = ShardDocument::empty(owner);
    shard
        .reserve(&OperationId::new(), "old", ResourceKind::Agent, &resource)
        .unwrap();
    shard.commit_exit(&resource, None).unwrap();
    put(file.as_ref(), &shard);
    let before = file.read().unwrap();

    let error = purge(data.path(), &state).unwrap_err();
    assert_eq!(error.to_string(), "Daemon shard owner mismatch");
    assert_eq!(file.read().unwrap(), before);
    assert!(archive.shard(owner).unwrap().read().unwrap().is_none());
}

#[test]
fn forget_workspace_never_rewrites_a_readable_visibility_file_past_its_limit() {
    let data = tempfile::tempdir().unwrap();
    let dir = data.path().join("daemon");
    ShardArchiveFiles::new(data.path()).unwrap();
    let state = lifecycle();
    let owner = DaemonGeneration::new();
    let other = WorkspaceId::new();
    let visibility = dir.join(VISIBILITY_FILE_NAME);
    // A compact JSON array can fit more rows than the current writer emits.
    // Never truncate another workspace's rows to make the pretty JSON fit.
    let mut rows: Vec<_> = (0..800)
        .map(|_| TerminalVisibilityRecord {
            terminal: terminal(owner, other),
            visibility: TerminalVisibility::unobserved(),
        })
        .collect();
    assert!(serde_json::to_vec_pretty(&rows).unwrap().len() >= MAX_VISIBILITY_FILE_BYTES);
    rows.push(TerminalVisibilityRecord {
        terminal: terminal(owner, state.workspace_id),
        visibility: TerminalVisibility::unobserved(),
    });
    let bytes = serde_json::to_vec(&rows).unwrap();
    assert!(bytes.len() <= MAX_VISIBILITY_FILE_BYTES);
    fs::write(&visibility, &bytes).unwrap();

    let error = purge(data.path(), &state).unwrap_err();
    assert_eq!(
        error.to_string(),
        "Terminal visibility document exceeds its byte limit"
    );
    assert_eq!(fs::read(&visibility).unwrap(), bytes);
}
