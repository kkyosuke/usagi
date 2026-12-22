//! Exercise the registration transaction against real, isolated stores.

use super::*;
use chrono::Utc;
use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::slice::from_ref;
use usagi_core::domain::{
    id::{AgentContinuationRef, AgentId, DaemonGeneration, OperationId},
    recent::{LastProjectSet, Unite},
    session_lifecycle::{ManagedSession, OperationJournal, OperationStatus, SessionLifecycle},
    settings::LocalSettings,
};
use usagi_core::infrastructure::{
    ipc::BuildIdentity, persistence::store_lock::StoreLock, store::settings::WorkspaceSettingsStore,
};
use usagi_core::usecase::workspace::{record_last_projects, register};
use usagi_daemon::infrastructure::{
    session_lifecycle::FileSessionLifecycle,
    session_worktree::{SystemGit, SystemSessionWorktreeIo},
    unix_transport::ensure_private_dir,
};
use usagi_daemon::usecase::{
    authority::registry::{GenerationEntry, RegistryDocument},
    generation::ProcessIdentity,
    session_runtime::{SessionLifecycleRepository, SessionRuntime, SessionRuntimeError},
};

fn fixture() -> (tempfile::TempDir, Storage) {
    let temp = tempfile::tempdir().unwrap();
    let data = temp.path().canonicalize().unwrap().join("data");
    ensure_private_dir(&data).unwrap();
    ensure_private_dir(&data.join("daemon")).unwrap();
    (temp, Storage::new(data))
}

fn register_dir(storage: &Storage, name: &str) -> Workspace {
    let root = storage.dir().parent().unwrap().join(name);
    fs::create_dir(&root).unwrap();
    register(storage, &root, name, Utc::now()).unwrap()
}

fn project(storage: &Storage, name: &str) -> (Workspace, WorkspaceState, WorkspaceLifecycleState) {
    let workspace = register_dir(storage, name);
    let state = workspace_state::resolve(&storage.dir().join("daemon"), &workspace.path).unwrap();
    let mut lifecycle = WorkspaceLifecycleState::new(WorkspaceId::new(), Utc::now());
    lifecycle
        .sessions
        .push(ManagedSession::adopt_available("push".into(), Utc::now()));
    DaemonLifecycleStore::new(state.dir())
        .initialize(&lifecycle, &workspace.path)
        .unwrap();
    (workspace, state, lifecycle)
}

#[test]
fn unregister_replaced_project_forgets_stranded_push_and_opens_fresh() {
    check_replacement(false);
}

#[test]
fn path_only_record_still_allows_forgetting_stranded_push_after_replacement() {
    check_replacement(true);
}

fn stranded_push(storage: &Storage) -> (Workspace, WorkspaceState, WorkspaceLifecycleState) {
    let (old, state, mut lifecycle) = project(storage, "project");
    let operation = OperationId::new();
    lifecycle.sessions[0].creator_agent_id = Some(AgentId::new());
    lifecycle.sessions[0].creator_continuation = Some(AgentContinuationRef::new());
    lifecycle.sessions[0].director_continuation = lifecycle.sessions[0].creator_continuation;
    lifecycle.sessions[0].lifecycle = SessionLifecycle::Deleting;
    lifecycle.sessions[0].operation_id = Some(operation);
    lifecycle.operations.push(OperationJournal {
        operation_id: operation,
        owner_daemon_generation: DaemonGeneration::new(),
        status: OperationStatus::Running,
        execution_attempt: 1,
        progress_revision: 0,
        semantic_key: "remove push".into(),
    });
    DaemonLifecycleStore::new(state.dir())
        .initialize(&lifecycle, &old.path)
        .unwrap();
    (old, state, lifecycle)
}

fn reopen(storage: &Storage, entry: &Workspace) -> (SessionRuntime, WorkspaceLifecycleState) {
    let state = workspace_state::resolve(&storage.dir().join("daemon"), &entry.path).unwrap();
    let runtime = SessionRuntime::open_at(
        entry.path.clone(),
        FileSessionLifecycle::new(state.dir()),
        storage.dir(),
        DaemonGeneration::new(),
        SystemGit,
        SystemSessionWorktreeIo::unreported(),
    )
    .unwrap();
    let (root, current) = FileSessionLifecycle::new(state.dir())
        .load_with_workspace()
        .unwrap()
        .unwrap();
    assert_eq!(root, entry.path);
    assert_eq!(runtime.workspace_id().unwrap(), current.workspace_id);
    assert_eq!(
        runtime.session_id("push"),
        Err(SessionRuntimeError::UnknownSession)
    );
    assert_eq!(current.operations, Vec::<OperationJournal>::new());
    (runtime, current)
}

fn check_replacement(path_only: bool) {
    let (_temp, storage) = fixture();
    let (old, state, lifecycle) = stranded_push(&storage);
    let (other, other_state, retained) = project(&storage, "project-other");
    if path_only {
        fs::write(
            state.dir().join("root.json"),
            serde_json::json!({ "root": old.path }).to_string(),
        )
        .unwrap();
    }
    let group = vec![old.path.clone(), other.path.clone()];
    storage
        .save_unites(&[Unite::new(group.clone(), Utc::now())])
        .unwrap();
    let last = LastProjectSet {
        paths: group,
        active: old.path.clone(),
    };
    record_last_projects(&storage, &last, |_| true).unwrap();
    fs::rename(&old.path, old.path.with_file_name("original")).unwrap();
    fs::create_dir(&old.path).unwrap();
    let settings = WorkspaceSettingsStore::new(&old.path);
    settings.initialize(&LocalSettings::default()).unwrap();
    let original = fs::read(settings.path()).unwrap();
    fs::write(old.path.join("user-file"), "new contents").unwrap();
    assert!(!state.matches_original());
    assert!(!old.path.join(".usagi/sessions/push").exists());

    assert_eq!(
        forget_registered(&storage, from_ref(&old), false).unwrap(),
        from_ref(&old.path)
    );
    assert!(!state.dir().exists());
    assert_eq!(fs::read(settings.path()).unwrap(), original);
    assert_eq!(
        fs::read_to_string(old.path.join("user-file")).unwrap(),
        "new contents"
    );
    assert_eq!(storage.load_workspaces().unwrap(), from_ref(&other));
    assert_eq!(
        storage.load_unites().unwrap()[0].paths,
        from_ref(&other.path)
    );
    assert_eq!(
        storage.load_last_projects().unwrap().unwrap().paths,
        [other.path]
    );
    assert_eq!(
        DaemonLifecycleStore::new(other_state.dir()).load().unwrap(),
        Some(retained)
    );

    let reopened = register(&storage, &old.path, "replacement", Utc::now()).unwrap();
    assert_eq!(reopened.name, "replacement");
    let (runtime, current) = reopen(&storage, &reopened);
    assert_ne!(current.workspace_id, lifecycle.workspace_id);
    assert_eq!(current.sessions, Vec::<ManagedSession>::new());
    assert_eq!(
        runtime.snapshot().unwrap()["sessions"],
        serde_json::json!([])
    );
}

#[test]
fn reopening_the_same_repository_reports_the_preserved_worktree_as_a_new_orphan() {
    use usagi_core::infrastructure::git::GitRunner;

    let (_temp, storage) = fixture();
    let (old, _, lifecycle) = stranded_push(&storage);
    for args in [
        &["init", "-b", "main"][..],
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "commit",
            "--no-gpg-sign",
            "--allow-empty",
            "-m",
            "initial",
        ],
        &[
            "worktree",
            "add",
            "-b",
            "usagi/push",
            ".usagi/sessions/push",
        ],
    ] {
        let output = SystemGit.run(&old.path, args).unwrap();
        assert!(output.success, "{}", output.stderr);
    }
    // Record the newly initialized Git directory before unregistering.
    let state = workspace_state::resolve(&storage.dir().join("daemon"), &old.path).unwrap();
    assert!(state.matches_original());
    let draft = old.path.join(".usagi/sessions/push/draft");
    fs::write(&draft, "uncommitted work").unwrap();
    forget_registered(&storage, from_ref(&old), false).unwrap();
    let registered = register(&storage, &old.path, &old.name, Utc::now()).unwrap();
    let (runtime, current) = reopen(&storage, &registered);

    assert_eq!(fs::read_to_string(&draft).unwrap(), "uncommitted work");
    assert_ne!(current.workspace_id, lifecycle.workspace_id);
    assert_eq!(current.sessions.len(), 1);
    let orphan = &current.sessions[0];
    let previous = &lifecycle.sessions[0];
    assert_ne!(orphan.session_id, previous.session_id);
    assert_ne!(orphan.worktree_id, previous.worktree_id);
    assert!(orphan.creator_agent_id.is_none());
    assert!(orphan.creator_continuation.is_none());
    assert!(orphan.director_continuation.is_none());
    assert!(orphan.operation_id.is_none());
    let row = &runtime.snapshot().unwrap()["sessions"][0];
    assert_eq!(row["name"], "push");
    assert_eq!(row["lifecycle"], "failed");
    assert_eq!(row["failure"]["stage"], "integrity");
    assert!(
        row["failure"]["summary"]
            .as_str()
            .unwrap()
            .contains("orphan session")
    );
}

#[test]
fn registration_and_directory_changes_revoke_old_cleanup_plans() {
    let (_temp, storage) = fixture();
    let (entry, state, lifecycle) = project(&storage, "test");
    let root = &entry.path;
    let mut previous_registration = entry.clone();
    previous_registration.created_at -= chrono::Duration::seconds(1);
    assert!(forget_registered(&storage, from_ref(&previous_registration), false).is_err());
    assert_eq!(
        forget_registered(&storage, from_ref(&entry), true).unwrap(),
        Vec::<PathBuf>::new()
    );
    assert!(clean_registered(&storage, &entry, Some(lifecycle.workspace_id)).is_err());
    fs::remove_dir(root).unwrap();
    assert!(
        clean_registered(
            &storage,
            &previous_registration,
            Some(lifecycle.workspace_id)
        )
        .is_err()
    );
    assert!(clean_registered(&storage, &entry, None).is_err());
    assert!(clean_registered(&storage, &entry, Some(WorkspaceId::new())).is_err());
    assert!(clean_unregistered(&storage, root, state.dir(), lifecycle.workspace_id).is_err());
    assert!(state.dir().is_dir());
    assert_eq!(storage.load_workspaces().unwrap(), from_ref(&entry));
    clean_registered(&storage, &entry, Some(lifecycle.workspace_id)).unwrap();
    assert!(!state.dir().exists());
    assert!(!root.exists());
    assert_eq!(storage.load_workspaces().unwrap(), Vec::<Workspace>::new());
}

#[test]
fn missing_project_only_cleans_its_exact_directory_and_rechecks_recreation() {
    let (_temp, storage) = fixture();
    let (entry, state, lifecycle) = project(&storage, "orphan");
    let root = &entry.path;
    storage.save_workspaces(&[]).unwrap();
    let clean = || clean_unregistered(&storage, root, state.dir(), lifecycle.workspace_id);
    assert!(clean().is_err());
    fs::remove_dir(root).unwrap();
    assert!(clean_unregistered(&storage, root, state.dir(), WorkspaceId::new()).is_err());
    assert!(clean_unregistered(&storage, root, storage.dir(), lifecycle.workspace_id).is_err());
    fs::create_dir(root).unwrap();
    assert!(clean().is_err());
    fs::remove_dir(root).unwrap();
    clean().unwrap();
    assert!(!state.dir().exists());
    assert!(!root.exists());
    assert!(clean().is_err());
}

#[test]
fn missing_unregistered_project_keeps_its_proof_until_history_can_be_pruned() {
    use usagi_core::usecase::ports::WorkspaceRepository;

    let (_temp, storage) = fixture();
    let (gone, state, lifecycle) = project(&storage, "gone");
    let other = register_dir(&storage, "other");
    let last = LastProjectSet {
        paths: vec![gone.path.clone(), other.path.clone()],
        active: gone.path.clone(),
    };
    let group = Unite::new(last.paths.clone(), Utc::now());
    storage.save_unites(from_ref(&group)).unwrap();
    // Older versions removed only the registration, leaving the tab history.
    storage.save_workspaces(from_ref(&other)).unwrap();
    fs::remove_dir(&gone.path).unwrap();
    let clean = || clean_unregistered(&storage, &gone.path, state.dir(), lifecycle.workspace_id);

    fs::write(storage.dir().join("last-projects.json"), "{").unwrap();
    assert!(clean().is_err());
    assert_eq!(storage.load_unites().unwrap(), from_ref(&group));
    assert_eq!(
        DaemonLifecycleStore::new(state.dir())
            .load()
            .unwrap()
            .as_ref(),
        Some(&lifecycle)
    );

    storage
        .transact(|tx| tx.replace_last_projects(Some(&last)))
        .unwrap();
    clean().unwrap();
    assert!(!state.dir().exists());
    assert_eq!(storage.load_workspaces().unwrap(), from_ref(&other));
    assert_eq!(
        storage.load_unites().unwrap(),
        [Unite::new(vec![other.path.clone()], group.updated_at)]
    );
    assert_eq!(
        storage.load_last_projects().unwrap(),
        Some(LastProjectSet {
            paths: vec![other.path.clone()],
            active: other.path,
        })
    );
}

#[test]
fn bulk_cleanup_shares_custody_and_skips_a_restored_project() {
    let (_temp, storage) = fixture();
    let (first, first_state, _) = project(&storage, "first");
    let (second, second_state, _) = project(&storage, "second");
    let (restored, retained, _) = project(&storage, "restored");
    for root in [&first.path, &second.path, &restored.path] {
        fs::remove_dir(root).unwrap();
    }
    let selected = [first.clone(), second.clone(), restored.clone()];
    fs::create_dir(&restored.path).unwrap();
    let removed = forget_registered(&storage, &selected, true).unwrap();
    assert_eq!(
        removed.into_iter().collect::<BTreeSet<_>>(),
        BTreeSet::from([first.path, second.path])
    );
    assert!(!first_state.dir().exists());
    assert!(!second_state.dir().exists());
    assert!(retained.dir().join("sessions.json").is_file());
    assert_eq!(storage.load_workspaces().unwrap(), [restored]);
}

#[test]
fn registry_only_and_failed_first_adoption_have_no_authority_over_other_data() {
    let (_temp, storage) = fixture();
    let (outer, state, _) = project(&storage, "outer");
    let inner = outer.path.join("inner");
    let nested = register(&storage, &inner, "inner", Utc::now()).unwrap();
    assert_eq!(
        forget_registered(&storage, &[nested], true).unwrap(),
        from_ref(&inner)
    );
    assert!(!inner.exists());
    assert!(state.dir().is_dir());
    let partial = register_dir(&storage, "partial");
    let marker = workspace_state::resolve(&storage.dir().join("daemon"), &partial.path).unwrap();
    let unknown = marker.dir().join("other-file");
    fs::write(&unknown, b"keep").unwrap();
    let selected = from_ref(&partial.path);
    assert!(forget_registered(&storage, from_ref(&partial), false).is_err());
    assert_eq!(fs::read(&unknown).unwrap(), b"keep");
    fs::remove_file(unknown).unwrap();
    assert_eq!(
        forget_registered(&storage, from_ref(&partial), false).unwrap(),
        selected
    );
    assert!(partial.path.is_dir());
    assert!(!marker.dir().exists());
    assert_eq!(storage.load_workspaces().unwrap(), [outer]);
}

#[test]
fn in_use_daemon_or_damaged_dispatch_leaves_the_registration_retryable() {
    let (_temp, storage) = fixture();
    let (entry, state, _) = project(&storage, "busy");
    let daemon = storage.dir().join("daemon");
    let unregister = || forget_registered(&storage, from_ref(&entry), false);
    for name in ["bootstrap.lock", "lifecycle.lock", "daemon.lock"] {
        let _held = clean::acquire_exclusive_fence(&daemon.join(name), BUSY).unwrap();
        assert!(
            unregister()
                .unwrap_err()
                .to_string()
                .contains("usagi daemon stop")
        );
        assert!(state.dir().is_dir());
    }
    {
        let _held = StoreLock::acquire(state.dir()).unwrap();
        assert!(unregister().is_err());
        assert!(state.dir().join("sessions.json").is_file());
    }
    for name in [
        "agent-restart.json",
        "agent-restart-intent.json",
        "dispatch.json",
    ] {
        let path = daemon.join(name);
        fs::write(&path, b"{").unwrap();
        assert!(unregister().is_err());
        assert!(state.dir().join("sessions.json").is_file());
        assert_eq!(storage.load_workspaces().unwrap(), from_ref(&entry));
        fs::remove_file(path).unwrap();
    }
    let worktree = entry.path.join(".usagi/sessions/push");
    fs::create_dir_all(&worktree).unwrap();
    fs::write(worktree.join("work"), b"keep").unwrap();
    unregister().unwrap();
    assert_eq!(fs::read(worktree.join("work")).unwrap(), b"keep");
}

#[test]
fn unverified_draining_writer_blocks_cleanup_and_retired_generation_does_not() {
    let (_temp, storage) = fixture();
    let (entry, _, _) = project(&storage, "retired");
    let path = storage.dir().join("daemon/generations.json");
    let mut document = RegistryDocument {
        generations: vec![GenerationEntry {
            generation: DaemonGeneration::new(),
            role: GenerationRole::Draining,
            endpoint: "test".into(),
            process: ProcessIdentity {
                pid: 0,
                start_identity: String::new(),
                process_group: 0,
            },
            expected_build: BuildIdentity::default(),
            verified_build: None,
            revision: 1,
        }],
        ..RegistryDocument::default()
    };
    let write = |doc: &RegistryDocument| {
        fs::write(&path, serde_json::to_vec(doc).unwrap()).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    };
    write(&document);
    assert!(forget_registered(&storage, from_ref(&entry), false).is_err());
    document.generations[0].role = GenerationRole::Retired;
    write(&document);
    forget_registered(&storage, &[entry], false).unwrap();
}

#[test]
fn refuse_cross_project_aliases_broken_markers_and_legacy_conflicts() {
    let (_temp, storage) = fixture();
    let (entry, state, target) = project(&storage, "alpha");
    let (other, sibling, mut distinct) = project(&storage, "beta");
    let daemon = storage.dir().join("daemon");
    let unregister = || forget_registered(&storage, from_ref(&entry), false);
    let lifecycle = DaemonLifecycleStore::new(sibling.dir());
    lifecycle.initialize(&target, &other.path).unwrap();
    assert!(unregister().is_err());
    distinct.sessions.clone_from(&target.sessions);
    lifecycle.initialize(&distinct, &other.path).unwrap();
    assert!(unregister().is_err());
    assert!(state.dir().join("sessions.json").is_file());
    lifecycle
        .initialize(
            &WorkspaceLifecycleState::new(WorkspaceId::new(), Utc::now()),
            &other.path,
        )
        .unwrap();

    let legacy = DaemonLifecycleStore::new(&daemon);
    legacy.initialize(&target, &entry.path).unwrap();
    assert!(unregister().is_err());
    legacy.initialize(&target, &other.path).unwrap();
    assert!(unregister().is_err());
    fs::remove_file(legacy.state_path()).unwrap();
    fs::create_dir(legacy.state_path()).unwrap();
    assert!(unregister().is_err());
    fs::remove_dir(legacy.state_path()).unwrap();

    let misplaced = daemon.join("w/wrong");
    fs::create_dir(&misplaced).unwrap();
    fs::copy(state.dir().join("root.json"), misplaced.join("root.json")).unwrap();
    assert!(unregister().is_err());
    fs::remove_file(misplaced.join("root.json")).unwrap();
    DaemonLifecycleStore::new(state.dir())
        .initialize(&target, &other.path)
        .unwrap();
    assert!(unregister().is_err());
    assert_eq!(storage.load_workspaces().unwrap(), [entry.clone(), other]);
}

#[test]
fn never_follow_symlinks_or_infer_absence_from_an_unreadable_path() {
    let (_temp, storage) = fixture();
    let (entry, state, _) = project(&storage, "alias");
    let link = entry.path.with_file_name("link");
    symlink(&entry.path, &link).unwrap();
    assert!(Target::read(storage.dir(), &link).is_err());
    assert!(Target::read(storage.dir(), &link.join("missing")).is_err());
    assert!(Target::read(storage.dir(), Path::new("relative")).is_err());
    let file = entry.path.join("file");
    fs::write(&file, "keep").unwrap();
    assert!(absent(&file.join("missing")).is_err());
    fs::remove_file(&link).unwrap();
    symlink(entry.path.join("gone"), &link).unwrap();
    assert!(Target::read(storage.dir(), &link.join("missing")).is_err());
    fs::remove_file(&link).unwrap();
    symlink(storage.dir(), &link).unwrap();
    assert!(forget_registered(&Storage::new(&link), &[entry], false).is_err());
    assert!(state.dir().is_dir());
}

#[test]
fn another_data_home_holding_the_project_blocks_every_removal_until_retry() {
    use usagi_core::domain::pr_inventory::PrInventory;
    use usagi_core::infrastructure::store::pr_inventory::{
        PrInventoryStore, PrInventoryStoreSnapshot,
    };

    let (_temp, storage) = fixture();
    let (entry, state, lifecycle) = project(&storage, "shared");
    let settings = WorkspaceSettingsStore::new(&entry.path);
    settings.initialize(&LocalSettings::default()).unwrap();
    let original = fs::read(settings.path()).unwrap();
    let prs = PrInventoryStore::new(storage.dir().join("daemon"));
    let mut inventory = PrInventoryStoreSnapshot::default();
    inventory
        .sessions
        .insert(lifecycle.sessions[0].session_id, PrInventory::default());
    prs.save(&inventory).unwrap();
    let fence = usagi_core::infrastructure::paths::workspace_fence_path(&entry.path);
    let unregister = || forget_registered(&storage, from_ref(&entry), false);
    {
        // A different daemon owns this project, without holding any lock in
        // the data home whose TUI requests removal.
        let _foreign = clean::acquire_exclusive_fence(&fence, BUSY).unwrap();
        assert!(unregister().unwrap_err().to_string().contains("USAGI_HOME"));
        assert_eq!(fs::read(settings.path()).unwrap(), original);
        assert_eq!(prs.load().unwrap(), inventory);
        assert_eq!(storage.load_workspaces().unwrap(), from_ref(&entry));
        assert_eq!(
            DaemonLifecycleStore::new(state.dir()).load().unwrap(),
            Some(lifecycle)
        );
    }
    unregister().unwrap();
    assert!(!settings.path().exists());
    assert_eq!(prs.load().unwrap(), PrInventoryStoreSnapshot::default());
    assert!(!state.dir().exists());
    assert!(fence.is_file());
}

#[test]
fn the_project_fence_outlives_removal_and_rejects_a_detached_node() {
    let (_temp, storage) = fixture();
    let (entry, state, _) = project(&storage, "older");
    let metadata = entry.path.join(STATE_DIR);
    fs::create_dir(&metadata).unwrap();
    let fence = usagi_core::infrastructure::paths::workspace_fence_path(&entry.path);
    let mut custody = exclude_writers(storage.dir()).unwrap();
    Target::read(storage.dir(), &entry.path)
        .unwrap()
        .unwrap()
        .purge(storage.dir(), false, &mut custody)
        .unwrap();
    assert!(fence.is_file());
    assert!(clean::acquire_exclusive_fence(&fence, BUSY).is_err());
    let held = &custody.projects[0];
    verify_project_fence(&state, held).unwrap();
    fs::rename(&fence, fence.with_file_name("detached")).unwrap();
    fs::write(&fence, "").unwrap();
    assert!(verify_project_fence(&state, held).is_err());
    let pinned = File::open(&metadata).unwrap();
    fs::rename(&metadata, entry.path.join("old-metadata")).unwrap();
    fs::create_dir(&metadata).unwrap();
    assert!(verify_project_dir(&state, &metadata, &pinned).is_err());
}

#[test]
fn a_project_whose_fence_is_the_singleton_does_not_contend_with_itself() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let data = root.join(STATE_DIR);
    ensure_private_dir(&data).unwrap();
    ensure_private_dir(&data.join("daemon")).unwrap();
    let state = workspace_state::resolve(&data.join("daemon"), &root).unwrap();
    let mut custody = exclude_writers(&data).unwrap();
    let target = Target {
        state,
        lifecycle: None,
    };
    let project = custody.guard_project(&target).unwrap().unwrap();
    verify_project_fence(&target.state, project).unwrap();
    assert!(clean::acquire_daemon_fence(&data.join("daemon")).is_err());
    drop(custody);
    clean::acquire_daemon_fence(&data.join("daemon")).unwrap();
}

#[test]
fn project_fences_reject_linked_or_untrusted_ancestors_and_files() {
    let (_temp, storage) = fixture();
    let (entry, state, _) = project(&storage, "untrusted");
    let local = entry.path.join(STATE_DIR);
    let daemon = local.join(WORKSPACE_FENCE_DIR);
    let fence = daemon.join(WORKSPACE_FENCE_FILE);
    let foreign = storage.dir().join("elsewhere");
    fs::create_dir(&foreign).unwrap();
    let sentinel = foreign.join("user-file");
    fs::write(&sentinel, "preserve").unwrap();
    let unregister = || forget_registered(&storage, from_ref(&entry), false);
    symlink(&foreign, &local).unwrap();
    assert!(unregister().is_err());
    assert!(!foreign.join(WORKSPACE_FENCE_DIR).exists());
    fs::remove_file(&local).unwrap();
    fs::create_dir(&local).unwrap();
    symlink(&foreign, &daemon).unwrap();
    assert!(unregister().is_err());
    assert!(!foreign.join(WORKSPACE_FENCE_FILE).exists());
    fs::remove_file(&daemon).unwrap();
    fs::create_dir(&daemon).unwrap();
    fs::set_permissions(&daemon, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(unregister().is_err());
    fs::set_permissions(&daemon, fs::Permissions::from_mode(0o700)).unwrap();
    symlink(&sentinel, &fence).unwrap();
    assert!(unregister().is_err());
    fs::remove_file(&fence).unwrap();
    fs::hard_link(&sentinel, &fence).unwrap();
    assert!(unregister().is_err());
    fs::remove_file(&fence).unwrap();
    fs::write(&fence, "").unwrap();
    fs::set_permissions(&fence, fs::Permissions::from_mode(0o666)).unwrap();
    assert!(unregister().is_err());
    assert_eq!(fs::read_to_string(&sentinel).unwrap(), "preserve");
    assert!(state.dir().join("sessions.json").is_file());
    assert_eq!(storage.load_workspaces().unwrap(), from_ref(&entry));
}

#[test]
fn relative_home_resolves_once_for_registry_and_orphan_state_but_refuses_links() {
    // Keep this fixture relative to the test process without changing its cwd
    // or environment while other tests run.
    let temp = tempfile::tempdir_in(".").unwrap();
    let base = temp.path().canonicalize().unwrap();
    let relative = base.strip_prefix(std::env::current_dir().unwrap()).unwrap();
    let data = base.join("r/local");
    fs::create_dir(base.join("r")).unwrap();
    ensure_private_dir(&data).unwrap();
    ensure_private_dir(&data.join("daemon")).unwrap();
    let storage = Storage::new(&data);
    let (entry, state, _) = project(&storage, "registered");
    let selected = Storage::new(relative.join("r/local"));
    assert!(selected.dir().is_relative());
    symlink(base.join("r"), base.join("alias")).unwrap();
    let linked = Storage::new(relative.join("alias/local"));
    assert!(forget_registered(&linked, from_ref(&entry), false).is_err());
    assert!(state.dir().is_dir());
    forget_registered(&selected, from_ref(&entry), false).unwrap();
    assert!(!state.dir().exists());
    assert_eq!(storage.load_workspaces().unwrap(), Vec::<Workspace>::new());

    let (missing, orphan, lifecycle) = project(&storage, "orphan");
    fs::remove_dir(&missing.path).unwrap();
    storage.save_workspaces(&[]).unwrap();
    let discovered = selected
        .dir()
        .join(orphan.dir().strip_prefix(&data).unwrap());
    clean_unregistered(
        &selected,
        &missing.path,
        &discovered,
        lifecycle.workspace_id,
    )
    .unwrap();
    assert!(!orphan.dir().exists());
}

#[test]
fn explicit_forget_never_creates_a_fence_in_a_missing_or_changed_project() {
    let (_temp, storage) = fixture();
    let (missing, _, _) = project(&storage, "gone");
    fs::remove_dir(&missing.path).unwrap();
    forget_registered(&storage, from_ref(&missing), false).unwrap();
    assert!(!missing.path.exists());

    let (entry, state, _) = project(&storage, "changed");
    let settings = WorkspaceSettingsStore::new(&entry.path);
    settings.initialize(&LocalSettings::default()).unwrap();
    fs::create_dir(entry.path.join(".git")).unwrap();
    assert!(!state.matches_original());
    forget_registered(&storage, from_ref(&entry), false).unwrap();
    assert!(
        !entry
            .path
            .join(STATE_DIR)
            .join(WORKSPACE_FENCE_DIR)
            .exists()
    );
    assert!(settings.path().is_file());
    assert!(!state.dir().exists());
}

#[test]
fn partial_adoption_checks_an_existing_fence_without_creating_one() {
    let (_temp, storage) = fixture();
    let entry = register_dir(&storage, "partial-fence");
    let daemon = storage.dir().join("daemon");
    let local = entry.path.join(STATE_DIR);
    let directory = local.join(WORKSPACE_FENCE_DIR);
    let fence = directory.join(WORKSPACE_FENCE_FILE);
    fs::create_dir(&local).unwrap();
    let attempt = || {
        workspace_state::resolve(&daemon, &entry.path).unwrap();
        forget_registered(&storage, from_ref(&entry), false)
    };
    attempt().unwrap();
    assert!(!directory.exists());

    let register_again = || register(&storage, &entry.path, &entry.name, entry.created_at).unwrap();
    register_again();
    ensure_private_dir(&directory).unwrap();
    attempt().unwrap();
    assert!(!fence.exists());

    register_again();
    let held = clean::acquire_exclusive_fence(&fence, BUSY).unwrap();
    assert!(attempt().is_err());
    assert_eq!(storage.load_workspaces().unwrap(), from_ref(&entry));
    drop(held);
    attempt().unwrap();
}
