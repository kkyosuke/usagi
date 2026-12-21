use std::fs;

use serde_json::json;
use usagi_core::domain::id::{DaemonGeneration, OperationId};
use usagi_core::infrastructure::ipc::SessionAction;
use usagi_daemon::infrastructure::session_lifecycle::FileSessionLifecycle;
use usagi_daemon::infrastructure::session_worktree::{SystemGit, SystemSessionWorktreeIo};
use usagi_daemon::usecase::session_runtime::{SessionRuntime, SessionRuntimeError};

#[test]
fn invalid_base_ref_is_rejected_before_a_worktree_effect() {
    let fixture = tempfile::tempdir().expect("temp dir");
    let workspace = fixture.path().join("workspace");
    fs::create_dir(&workspace).expect("workspace");
    let data_home = fixture.path().join("data");
    let mut runtime = SessionRuntime::open_at(
        workspace.clone(),
        FileSessionLifecycle::new(&data_home.join("daemon")),
        &data_home,
        DaemonGeneration::new(),
        SystemGit,
        SystemSessionWorktreeIo::unreported(),
    )
    .expect("session runtime");
    let operation_id = OperationId::new().as_str();

    assert_eq!(
        runtime.handle(
            SessionAction::Create,
            &operation_id,
            &json!({"name":"invalid-base-ref", "base_ref":"main"}),
        ),
        Err(SessionRuntimeError::InvalidRequest)
    );
    assert!(!workspace.join(".usagi/sessions/invalid-base-ref").exists());
}
