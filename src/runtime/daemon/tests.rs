//! daemon の振る舞いを固定するテスト。

#![coverage(off)] // coverage: reason=composition owner=daemon expires=2027-01-31 tests=module_unit_contract

use super::*;
use std::cell::Cell;
use std::process::Command;
use std::sync::atomic::AtomicUsize;

use usagi_daemon::usecase::generic_terminal::TerminalStoreSnapshot;
use usagi_daemon::usecase::runtime::{RuntimeStore, RuntimeStoreSnapshot};

use usagi_core::domain::{
    agent::{AgentResumeTarget, DaemonRestartAgent},
    id::{
        AgentRuntimeId, AgentRuntimeRef, ClientId, ConnectionId, DaemonGeneration, RequestId,
        SessionId, TerminalId, TerminalRef, WorkspaceId, WorktreeId,
    },
    terminal_launch::{TerminalLaunchRequest, TerminalLaunchScope, TerminalProfileId},
};
use usagi_core::infrastructure::ipc::{
    TerminalAction, TerminalGeometry, TerminalLaunchIntent, TerminalRequest,
};
use usagi_daemon::presentation::ipc::encode_terminal_response;
use usagi_daemon::usecase::terminal::SnapshotWire;
use usagi_daemon::usecase::terminal_ipc::{
    ResolvedTerminalScope, TerminalScopeResolveError, TerminalScopeResolver,
};
use usagi_daemon::usecase::terminal_owner::{TerminalOwner, TerminalRequestContext};

#[test]
fn daemon_panic_log_identifies_the_worker_and_build() {
    const FIXTURE: &str = "USAGI_TEST_PANIC_LOG_IDENTITY";
    if std::env::var_os(FIXTURE).is_some() {
        // Install the process-wide hook only in an isolated test process.
        install_panic_logger();
        assert!(
            std::thread::Builder::new()
                .name("usagi-panic-fixture".to_owned())
                .spawn(|| panic!("named worker failure"))
                .unwrap()
                .join()
                .is_err()
        );
        assert!(
            std::thread::spawn(|| panic::panic_any(42_u32))
                .join()
                .is_err()
        );
        return;
    }

    let directory = tempfile::tempdir().unwrap();
    let mut child = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "runtime::daemon::tests::daemon_panic_log_identifies_the_worker_and_build",
        ])
        .env(FIXTURE, "1")
        .env("USAGI_HOME", directory.path())
        .env("USAGI_RUNTIME_MODE", "local")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let pid = child.id();
    assert!(child.wait().unwrap().success());
    let log = std::fs::read_dir(directory.path().join("local/logs"))
        .unwrap()
        .map(|entry| std::fs::read_to_string(entry.unwrap().path()).unwrap())
        .collect::<String>();
    assert!(
        log.contains("daemon panicked: named worker failure"),
        "{log}"
    );
    assert!(
        log.contains("daemon panicked: non-string panic payload"),
        "{log}"
    );
    assert!(log.contains("thread: usagi-panic-fixture\n"), "{log}");
    assert!(log.contains("thread: <unnamed>\n"), "{log}");
    assert!(log.contains(&format!("pid: {pid}")), "{log}");
    let build = current_build();
    assert!(
        log.contains(&format!(
            "build: version={} commit={} target={} artifact={}",
            build.version, build.commit, build.target, build.artifact,
        )),
        "{log}"
    );
    assert!(log.contains("src/runtime/daemon/tests.rs:"), "{log}");
    // Also run this test under the shipping release profile: stripping symbols
    // used to turn every macOS frame into __mh_execute_header.
    assert!(log.contains("usagi::runtime::daemon::"), "{log}");
}

fn protocol_response(code: ErrorCode) -> Envelope {
    Envelope {
        protocol: usagi_core::infrastructure::ipc::ProtocolVersion {
            generation: 1,
            revision: 0,
        },
        daemon_generation: usagi_core::infrastructure::ipc::DaemonGeneration(
            "generation".to_owned(),
        ),
        kind: EnvelopeKind::Response {
            request_id: usagi_core::infrastructure::ipc::RequestId("request".to_owned()),
            outcome: ResponseOutcome::Error(usagi_core::infrastructure::ipc::ProtocolError::new(
                code,
                "safe reason",
            )),
            body: serde_json::Value::Null,
        },
    }
}

#[test]
fn daemon_error_log_policy_records_abnormal_responses_only() {
    for (code, expected) in [
        (ErrorCode::ProtocolMismatch, true),
        (ErrorCode::CapabilityMissing, true),
        (ErrorCode::GenerationMismatch, true),
        (ErrorCode::Unauthenticated, true),
        (ErrorCode::PermissionDenied, true),
        (ErrorCode::InvalidArgument, false),
        (ErrorCode::NotFound, false),
        (ErrorCode::StaleTarget, false),
        (ErrorCode::GenerationRolledOver, false),
        (ErrorCode::RevisionConflict, false),
        (ErrorCode::IdempotencyConflict, false),
        (ErrorCode::IdempotencyExpired, false),
        (ErrorCode::SequenceGap, false),
        (ErrorCode::ResourceExhausted, true),
        (ErrorCode::Backpressure, true),
        (ErrorCode::Busy, false),
        (ErrorCode::DeadlineExceeded, true),
        (ErrorCode::Cancelled, false),
        (ErrorCode::OwnershipUnknown, true),
        (ErrorCode::Unavailable, true),
        (ErrorCode::Internal, true),
        (ErrorCode::ResyncRequired, false),
    ] {
        assert_eq!(
            unexpected_daemon_response_entry("agent", &protocol_response(code)).is_some(),
            expected,
            "{code:?}"
        );
    }

    let entry =
        unexpected_daemon_response_entry("agent", &protocol_response(ErrorCode::Unavailable))
            .unwrap();
    assert!(entry.contains("surface=agent request=request code=Unavailable"));
    assert!(entry.contains("error_id=protocol"));
    assert!(entry.contains("message=safe reason"));

    let mut ok = protocol_response(ErrorCode::Unavailable);
    let EnvelopeKind::Response { outcome, .. } = &mut ok.kind else {
        unreachable!();
    };
    *outcome = ResponseOutcome::Ok;
    assert!(unexpected_daemon_response_entry("agent", &ok).is_none());
    ok.kind = EnvelopeKind::Request {
        request_id: usagi_core::infrastructure::ipc::RequestId("request".to_owned()),
        timeout_ms: None,
        body: serde_json::Value::Null,
    };
    assert!(unexpected_daemon_response_entry("agent", &ok).is_none());
}

#[test]
fn daemon_request_surface_never_copies_untrusted_kind_text() {
    for (kind, expected) in [
        ("mcp_child_claim", "mcp_child_claim"),
        ("rollover", "rollover"),
        ("tenant", "tenant"),
        ("session", "session"),
        ("agent", "agent"),
        ("agent_goal", "generic"),
        ("agent_inventory", "agent"),
        ("agent_workspace_observation", "agent"),
        ("diagnose_agents", "agent"),
        ("plan_daemon_restart_agents", "agent"),
        ("restart_agents", "agent"),
        ("resume_agent", "agent"),
        ("resume_agent_headless", "agent"),
        ("resume_agent_with_current_integration", "agent"),
        ("codex_session_capture", "codex_session_capture"),
        ("agent_phase_report", "agent_phase_report"),
        ("dispatch", "dispatch"),
        ("metrics", "metrics"),
        ("pr", "pr"),
        ("pr_batch", "pr"),
        ("pr_dismiss", "pr"),
        ("dispatch_tool", "dispatch_tool"),
        ("supervisor_tool", "generic"),
        ("supervisor_snapshot", "generic"),
        ("supervisor_control", "generic"),
        ("user_decision", "user_decision"),
        ("terminal", "terminal"),
        ("attacker\nforged log", "generic"),
    ] {
        assert_eq!(
            daemon_request_surface(&serde_json::json!({"kind": kind})),
            expected
        );
    }
    assert_eq!(daemon_request_surface(&serde_json::Value::Null), "unknown");
    assert_eq!(safe_log_token("request\nforged/値"), "request_forged____");
    assert_eq!(safe_log_token(&"x".repeat(129)).len(), 128);
}

#[test]
fn daemon_connection_logging_ignores_only_normal_peer_disconnects() {
    for kind in [
        std::io::ErrorKind::BrokenPipe,
        std::io::ErrorKind::ConnectionAborted,
        std::io::ErrorKind::ConnectionReset,
        std::io::ErrorKind::Interrupted,
        std::io::ErrorKind::NotConnected,
        std::io::ErrorKind::UnexpectedEof,
    ] {
        assert!(expected_client_disconnect(kind), "{kind:?}");
    }
    for kind in [
        std::io::ErrorKind::InvalidData,
        std::io::ErrorKind::OutOfMemory,
        std::io::ErrorKind::PermissionDenied,
        std::io::ErrorKind::TimedOut,
    ] {
        assert!(!expected_client_disconnect(kind), "{kind:?}");
    }
}

#[test]
fn daemon_pty_failure_entry_contains_identity_and_reason_without_launch_data() {
    let terminal = TerminalRef {
        daemon_generation: DaemonGeneration::new(),
        terminal_id: TerminalId::new(),
        workspace_id: WorkspaceId::new(),
        session_id: Some(SessionId::new()),
        worktree_id: WorktreeId::new(),
    };
    let entry = daemon_pty_failure_entry(
        "Agent",
        "spawn",
        &terminal,
        "PTY child spawn failed: executable not found",
    );
    assert!(entry.contains("daemon Agent PTY failed: action=spawn"));
    assert!(entry.contains(&format!("session={}", terminal.session_id.unwrap())));
    assert!(entry.contains("error=PTY child spawn failed: executable not found"));

    let root = TerminalRef {
        session_id: None,
        ..terminal
    };
    assert!(
        daemon_pty_failure_entry("terminal", "observe-child", &root, "missing pid")
            .contains("session=workspace-root")
    );
}

#[test]
fn only_a_pending_reap_leaves_an_error_log_entry() {
    use super::pty::pending_reap_entry;
    use usagi_daemon::infrastructure::pty::ReapOutcome;

    let terminal = TerminalRef {
        daemon_generation: DaemonGeneration::new(),
        terminal_id: TerminalId::new(),
        workspace_id: WorkspaceId::new(),
        session_id: Some(SessionId::new()),
        worktree_id: WorktreeId::new(),
    };
    assert_eq!(
        pending_reap_entry("Agent", ReapOutcome::Reaped, &terminal),
        None
    );
    let entry = pending_reap_entry("Agent", ReapOutcome::Pending, &terminal).unwrap();
    assert!(entry.contains("daemon Agent PTY failed: action=terminate-reap"));
    assert!(entry.contains(&format!("terminal={}", terminal.terminal_id.as_str())));
    assert!(entry.contains("a background reaper waits for it"));
}

#[test]
fn terminal_capacity_uses_the_global_setting_and_falls_back_safely() {
    let temporary = tempfile::tempdir().unwrap();
    assert_eq!(
        terminal_capacity_limit(temporary.path()),
        GENERIC_TERMINAL_LIMIT
    );

    let configured = usagi_core::domain::settings::Settings {
        terminal_max_concurrent: usagi_core::domain::settings::TerminalConcurrencyLimit::new(128)
            .unwrap(),
        ..usagi_core::domain::settings::Settings::default()
    };
    Storage::new(temporary.path())
        .save_settings(&configured)
        .unwrap();
    assert_eq!(terminal_capacity_limit(temporary.path()), 128);

    std::fs::write(
        temporary.path().join("settings.json"),
        br#"{"terminal_max_concurrent":0}"#,
    )
    .unwrap();
    assert_eq!(
        terminal_capacity_limit(temporary.path()),
        GENERIC_TERMINAL_LIMIT
    );
}

#[derive(Default)]
struct FixtureAgentStore;

impl RuntimeStore for FixtureAgentStore {
    fn save(
        &mut self,
        _: RuntimeStoreSnapshot,
    ) -> Result<(), usagi_daemon::usecase::resources::StoreError> {
        Ok(())
    }
}

#[derive(Default)]
struct FixtureAgentJournal;

impl OutputJournal for FixtureAgentJournal {
    fn append(&mut self, _: &Output) -> Result<(), ()> {
        Ok(())
    }
}

#[derive(Default)]
struct FixtureAgentPty;

impl PtySpawner for FixtureAgentPty {
    fn spawn(
        &mut self,
        _: &DurableLaunchSnapshot,
        _: &SpawnProvision,
        _: &TerminalRef,
    ) -> Result<ProcessIdentity, SpawnFailure> {
        Ok(ProcessIdentity {
            pid: 4_321,
            start_identity: "agent-fixture".into(),
            process_group: 4_321,
        })
    }

    fn terminate_reap(&mut self, _: &TerminalRef) -> Result<(), TerminateReapError> {
        Ok(())
    }
}

impl PtyWriter for FixtureAgentPty {
    fn write_all(&mut self, _: &[u8]) -> Result<(), PtyWriteError> {
        Ok(())
    }
}

pub(super) fn empty_agent_runtime(dispatch: DispatchStore) -> SharedAgentRuntime {
    Arc::new(SharedAgentState {
        owner: Mutex::new(AgentRuntime::with_dispatch(
            DaemonGeneration::new(),
            AdapterRegistry::new(),
            FixtureAgentStore,
            FixtureAgentJournal,
            FixtureAgentPty,
            AgentProfileId::new("claude").unwrap(),
            Geometry { cols: 80, rows: 24 },
            dispatch,
        )),
        readiness: Arc::new(SystemAgentReadiness::default()),
        launch_environment: None,
    })
}

#[test]
fn the_agent_owner_lock_probe_acquires_while_the_owner_lives_and_stops_after() {
    use usagi_daemon::usecase::lock_watch::ProbeTarget as _;

    let temp = tempfile::tempdir().unwrap();
    let agent = empty_agent_runtime(DispatchStore::new(temp.path()));
    let probe = agent::AgentOwnerLock(Arc::downgrade(&agent));
    assert!(probe.acquire());

    drop(agent);
    assert!(
        !probe.acquire(),
        "the probe must not keep the Agent owner alive"
    );
}

#[cfg(unix)]
#[test]
fn shutdown_ends_a_readiness_probe_before_its_budget() {
    use std::os::unix::fs::PermissionsExt as _;

    let fixture = tempfile::tempdir().unwrap();
    let program = fixture.path().join("codex");
    let pid_file = fixture.path().join("pid");
    std::fs::write(
        &program,
        format!(
            "#!/bin/sh\necho $$ >> '{}'\nexec sleep 30\n",
            pid_file.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
    let script = program.to_string_lossy().into_owned();
    let shutdown = Arc::new(AtomicBool::new(false));
    let readiness = Arc::new(SystemAgentReadiness::new(Arc::clone(&shutdown)));
    // A budget far beyond the test: only shutdown can end this probe in time.
    let bounds = ReadinessBounds {
        timeout: Duration::from_secs(30),
        output_limit: 16 * 1024,
    };
    let probe = {
        let readiness = Arc::clone(&readiness);
        std::thread::spawn(move || readiness.ready_command("codex", "/bin/sh", &[&script], bounds))
    };
    let started = Instant::now();
    while !pid_file.is_file() && started.elapsed() < Duration::from_secs(5) {
        std::thread::yield_now();
    }
    assert!(pid_file.is_file(), "fixture readiness child started");

    let requested = Instant::now();
    shutdown.store(true, Ordering::Release);
    assert_eq!(probe.join().unwrap(), AgentReadiness::Unavailable);
    assert!(
        requested.elapsed() < Duration::from_secs(5),
        "shutdown waited for the readiness budget: {:?}",
        requested.elapsed()
    );
}

#[cfg(unix)]
#[test]
fn readiness_timeout_coalesces_and_reaps_the_exact_child() {
    use std::os::unix::fs::PermissionsExt as _;

    let fixture = tempfile::tempdir().unwrap();
    let program = fixture.path().join("codex");
    let pid_file = fixture.path().join("pid");
    std::fs::write(
        &program,
        format!(
            "#!/bin/sh\necho $$ >> '{}'\ntrap '' TERM\nwhile :; do :; done\n",
            pid_file.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
    let script = program.to_string_lossy().into_owned();
    let readiness = Arc::new(SystemAgentReadiness {
        codex_version: None,
        claude_version: None,
        state: Mutex::new(ReadinessState::default()),
        completed: Condvar::new(),
        terminate_grace: Duration::from_millis(50),
        abort: Arc::new(AtomicBool::new(false)),
    });
    let bounds = ReadinessBounds {
        timeout: Duration::from_millis(150),
        output_limit: 16 * 1024,
    };
    let first = {
        let readiness = Arc::clone(&readiness);
        let script = script.clone();
        std::thread::spawn(move || readiness.ready_command("codex", "/bin/sh", &[&script], bounds))
    };
    let started = Instant::now();
    while !pid_file.is_file() && started.elapsed() < Duration::from_secs(1) {
        std::thread::yield_now();
    }
    assert!(pid_file.is_file(), "fixture readiness child started");
    let second = {
        let readiness = Arc::clone(&readiness);
        std::thread::spawn(move || readiness.ready_command("codex", "/bin/sh", &[&script], bounds))
    };
    assert_eq!(first.join().unwrap(), AgentReadiness::Unavailable);
    assert_eq!(second.join().unwrap(), AgentReadiness::Unavailable);

    let pids = std::fs::read_to_string(pid_file).unwrap();
    let pids = pids.lines().collect::<Vec<_>>();
    assert_eq!(pids.len(), 1, "concurrent callers share one provider child");
    let pid = pids[0].parse::<libc::pid_t>().unwrap();
    // SAFETY: signal 0 only observes whether the fixture PID remains.
    assert_eq!(unsafe { libc::kill(pid, 0) }, -1);
    assert_eq!(
        std::io::Error::last_os_error().raw_os_error(),
        Some(libc::ESRCH),
        "timed-out readiness child was reaped"
    );
}

#[test]
fn readiness_bounds_come_from_the_probed_product_not_a_shared_constant() {
    let agy = ReadinessBounds::for_probe(
        DefaultModel::readiness_command_for("agy").expect("Antigravity is a modelled product"),
    );
    let codex = ReadinessBounds::for_probe(
        DefaultModel::readiness_command_for("codex").expect("Codex is a modelled product"),
    );
    // The root carries whatever the vocabulary declares for that product
    // instead of re-imposing a budget of its own.
    assert_eq!(agy.timeout, DefaultModel::Agy.readiness_command().timeout());
    assert_eq!(
        agy.output_limit,
        DefaultModel::Agy.readiness_command().output_limit()
    );
    // `agy models` starts a language server and logs while it works, so its
    // budget is the larger one. A root that kept one shared constant — the
    // regression that reported an installed, authenticated CLI as
    // unavailable — would answer identically for both products here.
    assert!(agy.timeout > codex.timeout, "{agy:?} vs {codex:?}");
    assert!(
        agy.output_limit > codex.output_limit,
        "{agy:?} vs {codex:?}"
    );
}

#[cfg(unix)]
#[test]
fn readiness_probe_is_bounded_by_its_own_products_budget_not_a_shared_one() {
    use std::os::unix::fs::PermissionsExt as _;

    let fixture = tempfile::tempdir().unwrap();
    let program = fixture.path().join("slow-status");
    // A status command that answers after a delay and prints while it works
    // stands in for `agy models`, which starts a language server and logs
    // for the whole probe.
    std::fs::write(
        &program,
        "#!/bin/sh\nawk 'BEGIN { while (i++ < 400) print \"log line\" }' >&2\nsleep 0.3\necho ready\n",
    )
    .unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
    let program = program.to_string_lossy().into_owned();
    let grace = Duration::from_millis(50);

    // The product's own budget admits it.
    assert_eq!(
        bounded_readiness_command(
            &program,
            &[],
            ReadinessBounds {
                timeout: Duration::from_secs(10),
                output_limit: 256 * 1024,
            },
            grace,
            &AtomicBool::new(false),
        ),
        AgentReadiness::Ready
    );
    // A budget sized for a credential read terminates the same healthy CLI
    // and reports it unavailable.
    assert_eq!(
        bounded_readiness_command(
            &program,
            &[],
            ReadinessBounds {
                timeout: Duration::from_millis(50),
                output_limit: 256 * 1024,
            },
            grace,
            &AtomicBool::new(false),
        ),
        AgentReadiness::Unavailable
    );
    // So does a capture bound smaller than what a chatty probe prints.
    assert_eq!(
        bounded_readiness_command(
            &program,
            &[],
            ReadinessBounds {
                timeout: Duration::from_secs(10),
                output_limit: 64,
            },
            grace,
            &AtomicBool::new(false),
        ),
        AgentReadiness::Unavailable
    );
}

#[test]
fn readiness_failures_are_named_by_a_closed_reason() {
    for (observation, reasons) in [
        (ChildObservation::Success("ok".to_owned()), [None, None]),
        (ChildObservation::EmptyOutput, [None, None]),
        (
            ChildObservation::SpawnFailed,
            [Some("spawn_failed"), Some("spawn_failed")],
        ),
        (
            ChildObservation::ExitFailure,
            [Some("exit_failure"), Some("exit_failure")],
        ),
        (
            ChildObservation::TimedOut,
            [Some("timed_out"), Some("shutdown")],
        ),
        (
            ChildObservation::OutputTooLarge,
            [Some("output_too_large"), Some("output_too_large")],
        ),
        (
            ChildObservation::InvalidOutput,
            [Some("invalid_output"), Some("invalid_output")],
        ),
        (
            ChildObservation::ObservationFailed,
            [Some("observation_failed"), Some("observation_failed")],
        ),
    ] {
        // A concurrent shutdown changes only the cancelled/timed-out probe,
        // not a known spawn, exit, capture, or decoding failure.
        for (shutdown_requested, reason) in [false, true].into_iter().zip(reasons) {
            assert_eq!(
                readiness_failure_reason(&observation, shutdown_requested),
                reason,
                "{observation:?}, shutdown={shutdown_requested}"
            );
            assert_eq!(
                readiness_from_observation(&observation) == AgentReadiness::Ready,
                reason.is_none(),
                "{observation:?}"
            );
        }
    }
}

#[test]
fn readiness_separates_a_missing_signed_out_and_unresponsive_cli() {
    assert_eq!(
        readiness_from_observation(&ChildObservation::EmptyOutput),
        AgentReadiness::Ready
    );
    assert_eq!(
        readiness_from_observation(&ChildObservation::SpawnFailed),
        AgentReadiness::Missing
    );
    assert_eq!(
        readiness_from_observation(&ChildObservation::ExitFailure),
        AgentReadiness::SignedOut
    );
    for observation in [
        ChildObservation::TimedOut,
        ChildObservation::OutputTooLarge,
        ChildObservation::InvalidOutput,
        ChildObservation::ObservationFailed,
    ] {
        assert_eq!(
            readiness_from_observation(&observation),
            AgentReadiness::Unavailable,
            "{observation:?}"
        );
    }
}

#[test]
fn only_a_hand_opened_pane_admits_a_signed_out_cli() {
    use usagi_daemon::usecase::agent_ipc::{
        AGENT_CLI_NOT_INSTALLED, AGENT_CLI_NOT_RESPONDING, AGENT_CLI_SIGNED_OUT,
    };
    for (readiness, interactive, required) in [
        (AgentReadiness::Ready, None, None),
        (
            AgentReadiness::Missing,
            Some(AGENT_CLI_NOT_INSTALLED),
            Some(AGENT_CLI_NOT_INSTALLED),
        ),
        (AgentReadiness::SignedOut, None, Some(AGENT_CLI_SIGNED_OUT)),
        (
            AgentReadiness::Unavailable,
            Some(AGENT_CLI_NOT_RESPONDING),
            Some(AGENT_CLI_NOT_RESPONDING),
        ),
    ] {
        for (policy, expected) in [
            (ReadinessPolicy::Interactive, interactive),
            (ReadinessPolicy::Required, required),
        ] {
            let verdict = readiness_verdict(readiness, policy);
            assert_eq!(
                verdict.as_ref().err().map(|error| error.message.as_str()),
                expected,
                "{readiness:?} under {policy:?}"
            );
            match verdict {
                Ok(admitted) => assert_eq!(admitted, readiness),
                Err(error) => assert_eq!(error.code, ErrorCode::Unavailable),
            }
        }
    }
}

fn request_terminal_json(
    owner: &mut dyn TerminalOwner,
    connection: ConnectionId,
    client: ClientId,
    request_id: RequestId,
    _action: TerminalAction,
    payload: serde_json::Value,
    wire: SnapshotWire,
) -> Result<serde_json::Value, usagi_core::infrastructure::ipc::ProtocolError> {
    let request = serde_json::from_value(payload).unwrap();
    owner
        .handle(
            TerminalRequestContext {
                connection,
                client,
                request: request_id,
            },
            request,
        )
        .map(|response| encode_terminal_response(response, wire))
}

fn daemon_test_info() -> AppInfo {
    AppInfo {
        name: "usagi",
        version: "0.1.0",
    }
}

/// An instance lock fixture that was never acquired. These tests drive the
/// publication and retirement seams directly; custody supervision starts
/// only from the production `publish` path, which owns a real acquired lock.
/// The fixture is leaked so it can satisfy `IpcReady`'s borrow without every
/// call site threading an extra binding through its scope.
fn unacquired_instance_lock(data_dir: &Path) -> &'static FileInstanceLock {
    Box::leak(Box::new(FileInstanceLock {
        path: data_dir.join("daemon/daemon.lock"),
        held: RefCell::new(None),
    }))
}

/// A workspace fence fixture that is already owned, so `serve` tests reach
/// the publication and retirement seams under test. The real fence's own
/// acquire / refuse / owner-hint behaviour has dedicated tests.
struct AcquiredWorkspaceFence;

impl WorkspaceFence for AcquiredWorkspaceFence {
    fn acquire(&self) -> std::io::Result<WorkspaceFenceOutcome> {
        Ok(WorkspaceFenceOutcome::Acquired)
    }
}

fn fresh_ipc_ready<'a>(data_dir: &'a Path, _info: &'a AppInfo) -> IpcReady<'a> {
    IpcReady {
        data_dir,
        // These tests never reach the real publication path, so the workspace
        // root only has to be a resolved directory.
        workspace_root: data_dir,
        instance_lock: unacquired_instance_lock(data_dir),
        initial_fence: None,
        build: BuildIdentity {
            version: "test".to_owned(),
            commit: "test".to_owned(),
            target: "test".to_owned(),
            artifact: "test-artifact".to_owned(),
        },
        shutdown: Arc::new(ShutdownRequest::new()),
        published: AtomicBool::new(false),
        publication_attempted: AtomicBool::new(false),
        worker: RefCell::new(None),
        listener: RefCell::new(None),
        cleanup: RefCell::new(None),
    }
}

fn ipc_generation() -> usagi_core::infrastructure::ipc::DaemonGeneration {
    usagi_core::infrastructure::ipc::DaemonGeneration(
        usagi_core::domain::id::DaemonGeneration::new().as_str(),
    )
}

struct SupersededCleanup;

impl usagi_daemon::usecase::stop::StaleDaemonCleanup for SupersededCleanup {
    fn cleanup_if(
        &self,
        _store: &dyn usagi_daemon::usecase::serve::DaemonRecordPort,
        _expected: &usagi_core::domain::daemon::DaemonRecord,
    ) -> std::io::Result<StaleCleanup> {
        Ok(StaleCleanup::Superseded)
    }
}

fn replace_private_lock_after_flock(path: &Path) -> std::thread::JoinHandle<()> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

    let mut replacement = path.as_os_str().to_owned();
    replacement.push(".replacement");
    let replacement = PathBuf::from(replacement);
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&replacement)
        .unwrap();
    file.set_permissions(std::fs::Permissions::from_mode(0o600))
        .unwrap();
    drop(file);

    let acquired = Arc::new(std::sync::Barrier::new(2));
    let replaced = Arc::new(std::sync::Barrier::new(2));
    install_private_lock_after_flock_barrier(path, Arc::clone(&acquired), Arc::clone(&replaced));
    let path = path.to_path_buf();
    std::thread::spawn(move || {
        acquired.wait();
        std::fs::rename(replacement, path).unwrap();
        replaced.wait();
    })
}

fn assert_private_lock_descriptor(file: &std::fs::File) {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let metadata = file.metadata().unwrap();
    assert!(metadata.is_file());
    assert_eq!(metadata.uid(), unsafe { libc::geteuid() });
    assert_eq!(metadata.nlink(), 1);
    assert_eq!(metadata.permissions().mode() & 0o777, 0o600);
    let descriptor_flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFD) };
    assert_ne!(descriptor_flags, -1);
    assert_ne!(descriptor_flags & libc::FD_CLOEXEC, 0);
}

struct ImmediateTestShutdown;

impl ShutdownSignal for ImmediateTestShutdown {
    fn prepare(&self) -> std::io::Result<()> {
        Ok(())
    }

    fn wait(&self) -> std::io::Result<()> {
        Ok(())
    }
}

struct RecoveryOnlyReady<'a, 'b> {
    ready: &'a IpcReady<'b>,
    publishes: &'a Cell<u8>,
}

impl DaemonReady for RecoveryOnlyReady<'_, '_> {
    fn recover_stale_endpoint(&self) -> std::io::Result<()> {
        self.ready.recover_stale_endpoint()
    }

    fn publish(&self) -> std::io::Result<()> {
        self.publishes.set(self.publishes.get() + 1);
        Ok(())
    }

    fn quiesce(&self) -> std::io::Result<()> {
        Ok(())
    }

    fn retire(&self) -> std::io::Result<()> {
        Ok(())
    }
}

/// A generation authority that takes no authority at all.
///
/// The pre-registration recovery cases below never reach a bound endpoint, so
/// there is nothing for a real authority to claim; this keeps those cases
/// about the record and endpoint fence they are testing.
struct NoGenerationAuthority;

impl GenerationAuthority for NoGenerationAuthority {
    fn claim(&self) -> std::io::Result<()> {
        Ok(())
    }

    fn release(&self) -> std::io::Result<()> {
        Ok(())
    }
}

/// A [`ProcessIdentitySource`] that returns a fixed identity for any pid, so
/// `serve` tests can register a record without observing a real OS process.
struct FixedIdentitySource(&'static str);

impl ProcessIdentitySource for FixedIdentitySource {
    fn process_start_identity(&self, _pid: u32) -> std::io::Result<String> {
        Ok(self.0.to_string())
    }
}

#[test]
fn daemon_process_identity_observation_fences_pid_reuse_and_legacy_records() {
    let pid = std::process::id();
    let identity = ExactProcessControl.process_start_identity(pid).unwrap();
    assert_ne!(identity, "");
    let exact = DaemonRecord::identified(pid, identity.clone());
    assert_eq!(
        ExactProcessControl.observe(&exact),
        DaemonProcessObservation::Exact
    );

    let mismatch = DaemonRecord::identified(pid, format!("{identity}-other"));
    assert_eq!(
        ExactProcessControl.observe(&mismatch),
        DaemonProcessObservation::IdentityMismatch
    );
    assert_eq!(
        ExactProcessControl.observe(&DaemonRecord::new(pid)),
        DaemonProcessObservation::Unknown
    );
    let absent = DaemonRecord::identified(2_000_000_000, "not-present");
    assert_eq!(
        ExactProcessControl.observe(&absent),
        DaemonProcessObservation::Gone
    );
}

#[test]
fn forged_same_uid_endpoint_cannot_echo_another_process_record() {
    let directory = tempfile::tempdir_in("/tmp").unwrap();
    let data = directory.path();
    let generation = ipc_generation();
    let listener = SecureUnixListener::bind(data, generation.clone()).unwrap();
    let mut recorded = std::process::Command::new("sleep")
        .arg("5")
        .spawn()
        .unwrap();
    let record = DaemonRecord::identified(
        recorded.id(),
        process_start_identity(recorded.id()).unwrap(),
    );
    let store = DaemonRecordStore::new(FsRecordFile {
        path: data.join("daemon/daemon.json"),
    });
    store.save(&record).unwrap();
    let protocol = usagi_daemon::presentation::ipc::server_protocol(
        generation,
        "forged".into(),
        current_build(),
        record,
        paths::wire_workspace_root(data),
    );
    let server = std::thread::spawn(move || {
        let mut stream = loop {
            match listener.accept() {
                Ok(stream) => break stream,
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::yield_now();
                }
                Err(error) => panic!("forged endpoint accept failed: {error}"),
            }
        };
        stream.set_nonblocking(false).unwrap();
        let mut writer = stream.try_clone().unwrap();
        usagi_daemon::presentation::ipc::handshake(&mut stream, &mut writer, &protocol)
            .unwrap()
            .unwrap();
    });

    let clock = SystemClock::new();
    let error = connect_client(
        data,
        ClientPolicy::cli(),
        current_build(),
        ClientWorkspace::Bound {
            root: paths::wire_workspace_root(data),
        },
        |stream| deadline_transport(clock, stream, ClientPolicy::cli().timeout_ms),
    )
    .err()
    .expect("forged endpoint must be rejected");
    assert!(error.to_string().contains("endpoint owner"));
    server.join().unwrap();
    recorded.kill().unwrap();
    recorded.wait().unwrap();
}

#[test]
fn daemon_shutdown_signals_only_the_exact_child_incarnation() {
    let mut child = Command::new("sleep").arg("30").spawn().unwrap();
    let identity = ExactProcessControl
        .process_start_identity(child.id())
        .unwrap();
    let exact = DaemonRecord::identified(child.id(), identity.clone());
    let mismatch = DaemonRecord::identified(child.id(), format!("{identity}-reused"));

    let error = SigtermTerminator.terminate(&mismatch).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
    assert!(child.try_wait().unwrap().is_none());

    SigtermTerminator.terminate(&exact).unwrap();
    let status = child.wait().unwrap();
    assert!(!status.success());
}

#[test]
fn delayed_record_clear_cannot_remove_a_concurrent_replacement() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("daemon").join("daemon.json");
    let old_store = DaemonRecordStore::new(FsRecordFile { path: path.clone() });
    let old = usagi_core::domain::daemon::DaemonRecord::new(4242);
    let replacement = usagi_core::domain::daemon::DaemonRecord {
        pid: old.pid,
        process_start_identity: old.process_start_identity.clone(),
        started_at: old.started_at + chrono::Duration::nanoseconds(1),
    };
    old_store.save(&old).unwrap();
    let delayed_expected = old_store.load().unwrap().unwrap();

    let saved = Arc::new(std::sync::Barrier::new(2));
    let saved_by_replacement = Arc::clone(&saved);
    let replacement_for_thread = replacement.clone();
    let replacement_thread = std::thread::spawn(move || {
        let store = DaemonRecordStore::new(FsRecordFile { path });
        store.save(&replacement_for_thread).unwrap();
        saved_by_replacement.wait();
    });
    saved.wait();

    assert!(!old_store.clear_if(&delayed_expected).unwrap());
    assert_eq!(old_store.load().unwrap(), Some(replacement));
    replacement_thread.join().unwrap();
}

#[test]
fn failed_atomic_record_save_preserves_old_record_and_removes_temporary() {
    use std::os::unix::fs::PermissionsExt;

    let directory = tempfile::tempdir().unwrap();
    let daemon = directory.path().join("daemon");
    let path = daemon.join("daemon.json");
    let store = DaemonRecordStore::new(FsRecordFile { path: path.clone() });
    let old = usagi_core::domain::daemon::DaemonRecord::new(4242);
    let replacement = usagi_core::domain::daemon::DaemonRecord::new(4343);
    store.save(&old).unwrap();

    fail_record_write_before_rename(&path);
    assert!(store.save(&replacement).is_err());

    assert_eq!(store.load().unwrap(), Some(old));
    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert!(
        std::fs::read_dir(&daemon).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("daemon.json.tmp.")
        }),
        "failed save left a daemon record temporary behind"
    );
}

#[test]
fn lifecycle_private_files_override_a_restrictive_umask() {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    const FIXTURE: &str = "USAGI_TEST_RESTRICTIVE_DAEMON_UMASK";
    if std::env::var_os(FIXTURE).is_none() {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "runtime::daemon::tests::lifecycle_private_files_override_a_restrictive_umask",
                "--nocapture",
            ])
            .env(FIXTURE, "1")
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }

    // This branch runs in its own test subprocess, so changing the process
    // umask cannot perturb parallel tests or unrelated persistence stores.
    let directory = tempfile::Builder::new()
        .prefix("umask-")
        .tempdir_in("/tmp")
        .unwrap();
    let previous_umask = unsafe { libc::umask(0o777) };
    let data = directory.path().join("data");
    ensure_private_dir(&data).unwrap();
    let daemon = data.join("daemon");
    let first_bootstrap = acquire_bootstrap_lock(&data).unwrap();
    let bootstrap_metadata = first_bootstrap.metadata().unwrap();
    assert!(bootstrap_metadata.is_file());
    assert_eq!(bootstrap_metadata.uid(), unsafe { libc::geteuid() });
    assert_eq!(bootstrap_metadata.nlink(), 1);
    assert_eq!(bootstrap_metadata.mode() & 0o777, 0o600);
    let descriptor_flags = unsafe { libc::fcntl(first_bootstrap.as_raw_fd(), libc::F_GETFD) };
    assert_ne!(descriptor_flags, -1);
    assert_ne!(descriptor_flags & libc::FD_CLOEXEC, 0);
    drop(first_bootstrap);
    // Reopening after the creating fd closes is the regression boundary:
    // the former code left a mode-000 node under umask 0777.
    let bootstrap = acquire_bootstrap_lock(&data).unwrap();
    let lifecycle = acquire_lifecycle_lock_io_within(&data, PrivateLockWait::LIFECYCLE).unwrap();
    let reopened_flags = unsafe { libc::fcntl(bootstrap.as_raw_fd(), libc::F_GETFD) };
    assert_ne!(reopened_flags, -1);
    assert_ne!(reopened_flags & libc::FD_CLOEXEC, 0);
    let path = daemon.join("daemon.json");
    let store = DaemonRecordStore::new(FsRecordFile { path });
    store
        .save(&usagi_core::domain::daemon::DaemonRecord::new(4242))
        .unwrap();

    let instance = FileInstanceLock {
        path: daemon.join("daemon.lock"),
        held: RefCell::new(None),
    };
    assert!(instance.acquire().unwrap());
    let listener = SecureUnixListener::bind(
        &data,
        usagi_core::infrastructure::ipc::DaemonGeneration(
            usagi_core::domain::id::DaemonGeneration::new().as_str(),
        ),
    )
    .unwrap();

    for private_file in [
        "daemon.json",
        "daemon.lock",
        "record.lock",
        "bootstrap.lock",
        "lifecycle.lock",
        "current.json",
        "current.lock",
    ] {
        assert_eq!(
            std::fs::metadata(daemon.join(private_file))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600,
            "{private_file} did not override umask 0777"
        );
    }
    drop((listener, instance, lifecycle, bootstrap));
    unsafe {
        libc::umask(previous_umask);
    }
}

#[test]
fn all_lifecycle_locks_recover_a_crash_after_restrictive_umask_creation() {
    use std::os::unix::fs::PermissionsExt;

    const FIXTURE: &str = "USAGI_TEST_PRIVATE_LOCK_CREATE_CRASH";
    if std::env::var_os(FIXTURE).is_none() {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "runtime::daemon::tests::all_lifecycle_locks_recover_a_crash_after_restrictive_umask_creation",
                "--nocapture",
            ])
            .env(FIXTURE, "1")
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }

    // Isolate the process-global umask, then stop each lock immediately
    // after create_new. The next API call must recover that durable mode-000
    // residue and leave the same exact private invariant on every fd.
    let directory = tempfile::tempdir_in("/tmp").unwrap();
    let record_daemon = directory.path().join("record-daemon");
    let instance_daemon = directory.path().join("instance-daemon");
    let bootstrap_data = directory.path().join("bootstrap-data");
    ensure_private_dir(&record_daemon).unwrap();
    ensure_private_dir(&instance_daemon).unwrap();
    ensure_private_dir(&bootstrap_data).unwrap();
    let previous_umask = unsafe { libc::umask(0o777) };

    let record_path = record_daemon.join("daemon.json");
    let record_lock = record_daemon.join("record.lock");
    let store = DaemonRecordStore::new(FsRecordFile { path: record_path });
    fail_private_lock_after_create(&record_lock);
    assert!(store.load().is_err());
    assert_eq!(
        std::fs::metadata(&record_lock)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0
    );
    assert_eq!(store.load().unwrap(), None);
    let record_descriptor = lock_private_exclusive(
        &record_lock,
        "daemon record lock",
        PrivateLockModePolicy::CrashResidue,
        PrivateLockWait::RECORD,
    )
    .unwrap();
    assert_private_lock_descriptor(&record_descriptor);
    drop(record_descriptor);

    let instance_path = instance_daemon.join("daemon.lock");
    let failed_instance = FileInstanceLock {
        path: instance_path.clone(),
        held: RefCell::new(None),
    };
    fail_private_lock_after_create(&instance_path);
    assert!(failed_instance.acquire().is_err());
    assert_eq!(
        std::fs::metadata(&instance_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0
    );
    let instance = FileInstanceLock {
        path: instance_path,
        held: RefCell::new(None),
    };
    assert!(instance.acquire().unwrap());
    assert_private_lock_descriptor(instance.held.borrow().as_ref().unwrap());

    let bootstrap_path = bootstrap_data.join("daemon/bootstrap.lock");
    fail_private_lock_after_create(&bootstrap_path);
    assert!(acquire_bootstrap_lock(&bootstrap_data).is_err());
    assert_eq!(
        std::fs::metadata(&bootstrap_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0
    );
    let bootstrap = acquire_bootstrap_lock(&bootstrap_data).unwrap();
    assert_private_lock_descriptor(&bootstrap);

    let lifecycle_path = bootstrap_data.join("daemon/lifecycle.lock");
    fail_private_lock_after_create(&lifecycle_path);
    assert!(acquire_lifecycle_lock_io_within(&bootstrap_data, PrivateLockWait::LIFECYCLE).is_err());
    assert_eq!(
        std::fs::metadata(&lifecycle_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0
    );
    let lifecycle =
        acquire_lifecycle_lock_io_within(&bootstrap_data, PrivateLockWait::LIFECYCLE).unwrap();
    assert_private_lock_descriptor(&lifecycle);

    drop((lifecycle, bootstrap, instance));
    unsafe {
        libc::umask(previous_umask);
    }
}

/// The bootstrap section is bounded, and its contention is a distinct answer.
///
/// The section is entered on a machine-wide data directory by every surface,
/// including the TUI's render thread, and it is held across one
/// `connect_or_start` — a cold start, in the worst case. A blocking `flock`
/// there means any other usagi process (MCP server, CLI, rollover), or a
/// holder that was killed while wedged, stalls the UI without limit. So a
/// holder that outlasts the wait yields `BootstrapContended`, which tells the
/// surface to retry rather than that the daemon is absent.
#[test]
fn a_contended_bootstrap_section_returns_bounded_typed_contention() {
    let directory = tempfile::tempdir_in("/tmp").unwrap();
    let data_dir = directory.path().join("data");
    // Enter and leave once, so the uncontended path is the one that creates
    // the lock node and the `daemon/` directory chain.
    drop(acquire_bootstrap_lock(&data_dir).unwrap());

    // A second open file description on the same node: `flock` conflicts
    // across descriptions, so this is exactly what another process holding
    // the section looks like.
    let held = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(data_dir.join("daemon").join("bootstrap.lock"))
        .unwrap();
    FileExt::lock_exclusive(&held).unwrap();

    let wait = PrivateLockWait {
        limit: Duration::from_millis(120),
        poll: Duration::from_millis(10),
    };
    let started = Instant::now();
    let error = acquire_bootstrap_lock_within(&data_dir, wait)
        .expect_err("a held bootstrap section must not be entered");
    let elapsed = started.elapsed();

    assert_eq!(error, ClientError::BootstrapContended);
    assert_eq!(
        error.side_effect(),
        usagi_core::infrastructure::ipc::SideEffect::None
    );
    assert!(
        elapsed >= wait.limit,
        "the wait was actually spent: {elapsed:?}"
    );
    assert!(
        elapsed < wait.limit * 10,
        "the wait is bounded, not blocking: {elapsed:?}"
    );

    // Once the holder leaves, the same section is entered normally.
    FileExt::unlock(&held).unwrap();
    drop(held);
    let entered = acquire_bootstrap_lock_within(&data_dir, wait).unwrap();
    assert_private_lock_descriptor(&entered);
}

/// The wait must outlast one honest cold start, or a client that legitimately
/// waits for a peer's `daemon start` would report contention instead of using
/// the daemon that peer is about to publish.
#[test]
fn the_bootstrap_wait_outlasts_one_cold_start() {
    assert!(PrivateLockWait::BOOTSTRAP.limit > bootstrap::READINESS_CEILING);
    assert!(PrivateLockWait::BOOTSTRAP.poll < PrivateLockWait::BOOTSTRAP.limit);
    assert!(PrivateLockWait::RECORD.limit < PrivateLockWait::BOOTSTRAP.limit);
    assert!(PrivateLockWait::LIFECYCLE.limit > ROLLOVER_STARTUP_WINDOW * 2);
    assert!(PrivateLockWait::LIFECYCLE.poll < PrivateLockWait::LIFECYCLE.limit);
}

/// Every daemon socket this composition root builds carries an armed
/// end-to-end deadline, so no surface can be handed an unbounded stream: the
/// only client type is [`LaneClient`], and its transport fails closed once
/// the budget is spent.
#[test]
fn the_lane_transport_bounds_reads_and_writes_by_construction() {
    let (client_socket, peer) = std::os::unix::net::UnixStream::pair().unwrap();
    let mut lane = deadline_transport(SystemClock::new(), client_socket, 40);

    // The peer is alive and simply never answers, which is the shape a hung
    // daemon has: without the armed deadline this read would never return.
    let started = Instant::now();
    let mut byte = [0_u8; 1];
    let error = lane.read(&mut byte).unwrap_err();
    let elapsed = started.elapsed();
    assert!(matches!(
        error.kind(),
        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
    ));
    assert!(elapsed < Duration::from_secs(2), "bounded: {elapsed:?}");

    // The budget is spent, so the next call fails without touching the OS;
    // re-arming is what gives the next request its own budget.
    assert_eq!(
        lane.read(&mut byte).unwrap_err().kind(),
        std::io::ErrorKind::TimedOut
    );
    usagi_core::infrastructure::client::RearmableStream::rearm(&mut lane, 40);
    assert!(lane.write(b"x").is_ok());
    drop(peer);
}

#[test]
fn record_lock_rejects_a_path_replacement_after_flock() {
    let directory = tempfile::tempdir_in("/tmp").unwrap();
    let daemon = directory.path().join("daemon");
    ensure_private_dir(&daemon).unwrap();
    let record_lock = daemon.join("record.lock");
    let store = DaemonRecordStore::new(FsRecordFile {
        path: daemon.join("daemon.json"),
    });
    let replacement = replace_private_lock_after_flock(&record_lock);

    let error = store.load().unwrap_err();
    replacement.join().unwrap();
    assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
    assert!(error.to_string().contains("daemon record lock"));
    assert_eq!(store.load().unwrap(), None);
}

#[test]
fn instance_lock_rejects_a_path_replacement_after_flock() {
    let directory = tempfile::tempdir_in("/tmp").unwrap();
    let daemon = directory.path().join("daemon");
    ensure_private_dir(&daemon).unwrap();
    let path = daemon.join("daemon.lock");
    let instance = FileInstanceLock {
        path: path.clone(),
        held: RefCell::new(None),
    };
    let replacement = replace_private_lock_after_flock(&path);

    let error = instance.acquire().unwrap_err();
    replacement.join().unwrap();
    assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
    assert!(error.to_string().contains("daemon instance lock"));
    assert!(instance.held.borrow().is_none());
    let retry = FileInstanceLock {
        path,
        held: RefCell::new(None),
    };
    assert!(retry.acquire().unwrap());
}

/// Build a fence for `workspace` as `pid` would see it.
fn workspace_fence(workspace: &Path, pid: u32) -> FileWorkspaceFence {
    let workspace = paths::canonical_workspace_root(workspace).unwrap();
    FileWorkspaceFence {
        path: paths::workspace_fence_path(&workspace),
        workspace,
        pid,
        patience: WORKSPACE_FENCE_PATIENCE,
        held: Mutex::new(None),
    }
}

/// A fence that refuses at once instead of waiting a departing owner out.
///
/// A refusal assertion only asks who owns the workspace *now*, so waiting the
/// production patience out adds seconds per assertion without changing the
/// answer. The acquiring calls keep the real constant.
fn impatient_workspace_fence(workspace: &Path, pid: u32) -> FileWorkspaceFence {
    let mut fence = workspace_fence(workspace, pid);
    fence.patience = Duration::ZERO;
    fence
}

#[test]
fn workspace_fence_refuses_a_second_owner_and_names_its_pid() {
    let workspace = tempfile::tempdir_in("/tmp").unwrap();
    let owner = workspace_fence(workspace.path(), 4242);
    assert_eq!(owner.acquire().unwrap(), WorkspaceFenceOutcome::Acquired);

    // A second daemon over the same workspace is refused and can name the
    // live owner, which is the only cross-data-directory discovery it has.
    let second = workspace_fence(workspace.path(), 5252);
    assert_eq!(
        second.acquire().unwrap(),
        WorkspaceFenceOutcome::Held {
            workspace: paths::canonical_workspace_root(workspace.path())
                .unwrap()
                .display()
                .to_string(),
            owner: Some(4242),
        }
    );
    assert!(second.held.lock().unwrap().is_none());

    // The fence node lives in a daemon-private directory beside — not inside
    // — the runtime-mode children, and the OS releases it with the owner.
    assert_eq!(
        owner.path,
        paths::canonical_workspace_root(workspace.path())
            .unwrap()
            .join(".usagi/daemon/daemon.lock")
    );
    drop(owner);
    let third = workspace_fence(workspace.path(), 6262);
    assert_eq!(third.acquire().unwrap(), WorkspaceFenceOutcome::Acquired);
}

#[test]
fn singleton_owners_refresh_the_home_workspace_hint_only_after_locking() {
    let home = tempfile::tempdir_in("/tmp").unwrap();
    ensure_private_dir_all(&home.path().join(".usagi/daemon")).unwrap();
    let other = tempfile::tempdir_in("/tmp").unwrap();
    let observer = impatient_workspace_fence(home.path(), 1234);
    let workspace = workspace_fence(other.path(), std::process::id());
    let lock = process_instance_lock(observer.path.clone(), &workspace);
    assert!(lock.acquire().unwrap());
    assert!(standby::acquire_promoted_instance_lock(&observer.path, 4567).is_err());
    let held_by = |pid| WorkspaceFenceOutcome::Held {
        workspace: observer.workspace.display().to_string(),
        owner: Some(pid),
    };
    assert_eq!(observer.acquire().unwrap(), held_by(std::process::id()));
    drop(lock);

    let promoted = standby::acquire_promoted_instance_lock(&observer.path, 4567).unwrap();
    // A cold start that loses to the promoted generation must not
    // publish its own PID on the shared lock.
    let contender = process_instance_lock(observer.path.clone(), &workspace);
    assert!(!contender.acquire().unwrap());
    assert!(contender.locked_inode().is_none());
    assert_eq!(observer.acquire().unwrap(), held_by(4567));
    drop(promoted);
    assert_eq!(observer.acquire().unwrap(), WorkspaceFenceOutcome::Acquired);
}

#[test]
fn a_home_workspace_reuses_its_fence_as_the_instance_lock() {
    let home = tempfile::tempdir_in("/tmp").unwrap();
    ensure_private_dir_all(&home.path().join(".usagi/daemon")).unwrap();
    let workspace = workspace_fence(home.path(), 4242);
    let instance_path = home.path().join(".usagi/daemon/daemon.lock");
    assert!(lock_paths_alias(&instance_path, &instance_path));
    let instance = process_instance_lock(instance_path.clone(), &workspace);

    assert!(matches!(
        &instance,
        ProcessInstanceLock::WorkspaceAlias { .. }
    ));
    // One descriptor supplies both invariants, so this workspace is never given
    // back: releasing the fence would release the single-instance guard with it
    // and let a second daemon start on this data directory.
    assert!(instance.aliases_workspace_fence());
    assert_eq!(
        instance.acquire().unwrap_err().to_string(),
        "daemon workspace fence must be acquired before its aliased instance lock"
    );
    assert_eq!(
        workspace.acquire().unwrap(),
        WorkspaceFenceOutcome::Acquired
    );
    assert!(instance.acquire().unwrap());
    assert!(instance.locked_inode().is_some());

    let alias = home.path().join("daemon-alias");
    std::os::unix::fs::symlink(home.path().join(".usagi/daemon"), &alias).unwrap();
    assert!(lock_paths_alias(&alias.join("daemon.lock"), &instance_path));
    let replaced_alias = process_instance_lock(alias.join("daemon.lock"), &workspace);
    assert!(matches!(
        &replaced_alias,
        ProcessInstanceLock::WorkspaceAlias { .. }
    ));
    std::fs::remove_file(&alias).unwrap();
    assert!(replaced_alias.acquire().is_err());
    assert!(!lock_paths_alias(
        &home.path().join(".usagi/daemon/other.lock"),
        &instance_path
    ));
    assert!(!lock_paths_alias(
        &home.path().join("missing/daemon.lock"),
        &instance_path
    ));

    let independent_path = home.path().join(".usagi/local/daemon/daemon.lock");
    ensure_private_dir_all(independent_path.parent().unwrap()).unwrap();
    let independent = process_instance_lock(independent_path, &workspace);
    assert!(matches!(&independent, ProcessInstanceLock::Independent(_)));
    assert!(!independent.aliases_workspace_fence());
    assert!(independent.acquire().unwrap());
    assert!(independent.locked_inode().is_some());
    if let ProcessInstanceLock::Independent(lock) = &independent {
        assert!(InstanceLockCustody::locked_inode(lock).is_some());
    }

    // The shared descriptor still excludes another process description; it
    // only prevents this process from contending with itself.
    let mut second = workspace_fence(home.path(), 5252);
    second.patience = Duration::ZERO;
    assert_eq!(
        second.acquire().unwrap(),
        WorkspaceFenceOutcome::Held {
            workspace: paths::canonical_workspace_root(home.path())
                .unwrap()
                .display()
                .to_string(),
            owner: Some(4242),
        }
    );
}

#[test]
fn workspace_fence_narrows_the_exact_legacy_owner_mode() {
    use std::os::unix::fs::PermissionsExt;

    let workspace = tempfile::tempdir_in("/tmp").unwrap();
    let fence = workspace_fence(workspace.path(), 4242);
    std::fs::create_dir_all(fence.workspace.join(paths::STATE_DIR)).unwrap();
    ensure_private_dir(fence.path.parent().unwrap()).unwrap();
    std::fs::write(&fence.path, []).unwrap();
    std::fs::set_permissions(&fence.path, std::fs::Permissions::from_mode(0o644)).unwrap();

    assert_eq!(fence.acquire().unwrap(), WorkspaceFenceOutcome::Acquired);
    assert_eq!(
        std::fs::metadata(&fence.path).unwrap().permissions().mode() & 0o777,
        0o600
    );
}

#[test]
fn workspace_fence_refuses_through_a_symlinked_or_relative_spelling() {
    let root = tempfile::tempdir_in("/tmp").unwrap();
    let workspace = root.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let owner = workspace_fence(&workspace, 4242);
    assert_eq!(owner.acquire().unwrap(), WorkspaceFenceOutcome::Acquired);

    let link = root.path().join("link");
    std::os::unix::fs::symlink(&workspace, &link).unwrap();
    for spelling in [
        link,
        workspace.join("."),
        workspace.join("..").join("workspace"),
    ] {
        let refused = workspace_fence(&spelling, 5252);
        assert!(
            matches!(
                refused.acquire().unwrap(),
                WorkspaceFenceOutcome::Held {
                    owner: Some(4242),
                    ..
                }
            ),
            "{} escaped the workspace fence",
            spelling.display()
        );
    }
}

#[test]
fn workspace_fence_refuses_when_the_owner_hint_is_unreadable() {
    let workspace = tempfile::tempdir_in("/tmp").unwrap();
    let owner = workspace_fence(workspace.path(), 4242);
    assert_eq!(owner.acquire().unwrap(), WorkspaceFenceOutcome::Acquired);

    // A holder killed between `flock` and publishing its hint leaves an empty
    // node. The refusal must stand; only the diagnostic pid is lost.
    std::fs::write(&owner.path, "").unwrap();
    let refused = workspace_fence(workspace.path(), 5252);
    assert_eq!(
        refused.acquire().unwrap(),
        WorkspaceFenceOutcome::Held {
            workspace: paths::canonical_workspace_root(workspace.path())
                .unwrap()
                .display()
                .to_string(),
            owner: None,
        }
    );

    // So does a garbled or over-long line.
    std::fs::write(&owner.path, "x".repeat(128)).unwrap();
    assert!(matches!(
        workspace_fence(workspace.path(), 5252).acquire().unwrap(),
        WorkspaceFenceOutcome::Held { owner: None, .. }
    ));
}

#[test]
fn workspace_fence_rejects_a_path_replacement_after_flock() {
    let workspace = tempfile::tempdir_in("/tmp").unwrap();
    let fence = workspace_fence(workspace.path(), 4242);
    // Create the parent chain first: the replacement thread races the
    // pathname, not the directory setup.
    std::fs::create_dir_all(fence.workspace.join(paths::STATE_DIR)).unwrap();
    ensure_private_dir(fence.path.parent().unwrap()).unwrap();
    let replacement = replace_private_lock_after_flock(&fence.path);

    let error = fence.acquire().unwrap_err();
    replacement.join().unwrap();
    assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
    assert!(error.to_string().contains("daemon workspace fence"));
    assert!(fence.held.lock().unwrap().is_none());
}

#[test]
fn cold_restart_root_requires_an_absolute_live_tenant_and_accepts_old_inventory() {
    use usagi_core::infrastructure::ipc::TenantInventory;

    let mut inventory: TenantInventory = serde_json::from_value(serde_json::json!({
        "tenants": [
            {"root": "/a", "sessions": 0, "live_runtimes": 0},
            {"root": "/b", "sessions": 0, "live_runtimes": 0}
        ]
    }))
    .unwrap();
    assert_eq!(cold_restart_root(&inventory), Some(Path::new("/a")));
    inventory.initial_root = Some("/b".into());
    assert_eq!(cold_restart_root(&inventory), Some(Path::new("/b")));
    inventory.initial_root = Some("/unowned".into());
    assert_eq!(cold_restart_root(&inventory), Some(Path::new("/a")));
    inventory.tenants[0].root = "relative".into();
    assert_eq!(cold_restart_root(&inventory), None);
    inventory.tenants.clear();
    assert_eq!(cold_restart_root(&inventory), None);
}

#[test]
fn bound_workspace_root_canonicalizes_and_fails_on_an_unresolvable_root() {
    let workspace = tempfile::tempdir_in("/tmp").unwrap();
    let daemon = workspace.path().join("data/daemon");
    ensure_private_dir_all(&daemon).unwrap();

    // With no durable state the bound root is the (canonicalized) startup
    // directory, which is what the session runtime would adopt.
    assert_eq!(
        bound_workspace_root(&daemon, &workspace.path().join(".")).unwrap(),
        paths::canonical_workspace_root(workspace.path()).unwrap()
    );
    assert_eq!(
        standby_workspace_state_dir(&daemon, workspace.path())
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::NotFound,
        "a standby never initializes the first durable workspace"
    );

    // A startup directory that no longer resolves is a startup failure, not a
    // fence that silently keys some other path.
    let error = bound_workspace_root(&daemon, &workspace.path().join("absent")).unwrap_err();
    assert!(error.to_string().contains("workspace root"), "{error}");

    // Unreadable durable state fails the same way, rather than falling back
    // to a candidate the runtime would not adopt. Here the unreadable
    // document is the workspace's own, inside its state subtree.
    let canonical = paths::canonical_workspace_root(workspace.path()).unwrap();
    let state_dir = workspace_state::resolve(&daemon, &canonical)
        .unwrap()
        .dir()
        .to_path_buf();
    std::fs::write(state_dir.join("sessions.json"), "not json").unwrap();
    assert!(
        bound_workspace_root(&daemon, workspace.path())
            .unwrap_err()
            .to_string()
            .contains("Storage")
    );
}

/// A CLI or MCP client is as entitled to open a workspace as the TUI is.
/// Refusing here is what forced an operator to open every new repository in
/// the TUI once before their CLI would work in it.
#[test]
#[allow(clippy::too_many_lines)] // Full Bound resolution and host-client auth adoption flow in one fixture.
fn a_bound_client_adopts_the_repository_it_is_running_inside() {
    use usagi_core::infrastructure::ipc::WorkspaceResolver;

    let temporary = tempfile::tempdir_in("/tmp").unwrap();
    let data = temporary.path().join("data");
    let held = temporary.path().join("held");
    std::fs::create_dir_all(&data).unwrap();
    std::fs::create_dir_all(&held).unwrap();
    let daemon_dir = data.join("daemon");
    let held_root = paths::canonical_workspace_root(&held).unwrap();
    let tenants = Arc::new(TenantRegistry::new(
        daemon_dir.clone(),
        FileWorkspaceFences {
            singleton: None,
            pid: std::process::id(),
        },
        SystemTenantOpener {
            data_home: data,
            generation: usagi_core::domain::id::DaemonGeneration::new(),
        },
        DEFAULT_TENANT_LIMIT,
    ));
    tenants.adopt_initial(&held_root).unwrap();
    let resolver = TenantWorkspaces {
        tenants: Arc::clone(&tenants),
        daemon_dir: daemon_dir.clone(),
        initial: held_root.clone(),
        gate: AdmissionGate::new(
            usagi_core::domain::id::DaemonGeneration::new(),
            GenerationRole::Active,
        ),
        expected_client_auth: None,
    };
    let wire = |root: &Path| paths::wire_workspace_root(root);

    // Standing in a plain directory opens nothing.
    let outside = tempfile::tempdir_in("/tmp").unwrap();
    let refusal = resolver
        .resolve(
            Some(&ClientWorkspace::Bound {
                root: wire(&paths::canonical_workspace_root(outside.path()).unwrap()),
            }),
            None,
        )
        .unwrap_err();
    assert!(usagi_core::infrastructure::ipc::is_workspace_mismatch(
        &refusal
    ));
    assert!(
        refusal.message.contains("run this from a repository root"),
        "the refusal gives the caller no next step: {refusal:?}"
    );
    assert!(
        refusal.message.contains("usagi open"),
        "the refusal omits the way to open a directory that is not a repository: {refusal:?}"
    );
    // The refusal names what this daemon really holds, not the root it just
    // refused — naming that one is what made the message contradict itself.
    assert!(refusal.message.contains(&wire(&held_root)), "{refusal:?}");
    assert_eq!(tenants.adopted().len(), 1);

    // Standing *at* a repository this daemon has never seen opens it. That
    // is the whole of what a bound declaration may open.
    let project = temporary.path().join("project");
    std::fs::create_dir_all(project.join(".git")).unwrap();
    std::fs::create_dir_all(project.join("crates/core")).unwrap();
    std::fs::create_dir_all(project.join(".usagi/sessions/worker/.git")).unwrap();
    let project_root = paths::canonical_workspace_root(&project).unwrap();

    // Below it, nothing is opened. A dotfiles repository at `$HOME` is an
    // ordinary setup, so searching upwards would let `usagi session create`
    // in any plain directory under it fence `$HOME` and open a branch in the
    // caller's dotfiles. Standing at a repository says which workspace is
    // meant; standing anywhere underneath one does not.
    for below in [
        project_root.join("crates/core"),
        project_root.join(".usagi/sessions/worker"),
    ] {
        let refusal = resolver
            .resolve(Some(&ClientWorkspace::Bound { root: wire(&below) }), None)
            .unwrap_err();
        assert!(
            usagi_core::infrastructure::ipc::is_workspace_mismatch(&refusal),
            "{below:?} opened a workspace from below its root"
        );
    }
    assert_eq!(tenants.adopted().len(), 1);

    // When host client auth is configured, unauthenticated Bound adoption is
    // refused while presenting the expected token adopts the repository.
    let auth_guard = Arc::new(
        usagi_daemon::infrastructure::unix_transport::create_client_auth_token(
            daemon_dir.parent().unwrap(),
            "bound-auth-test",
        )
        .unwrap(),
    );
    let gated_resolver = TenantWorkspaces {
        tenants: Arc::clone(&tenants),
        daemon_dir,
        initial: held_root,
        gate: AdmissionGate::new(
            usagi_core::domain::id::DaemonGeneration::new(),
            GenerationRole::Active,
        ),
        expected_client_auth: Some(Arc::clone(&auth_guard)),
    };
    let unauth_bound = gated_resolver
        .resolve(
            Some(&ClientWorkspace::Bound {
                root: wire(&project_root),
            }),
            None,
        )
        .unwrap_err();
    assert_eq!(
        unauth_bound.code,
        usagi_core::infrastructure::ipc::ErrorCode::PermissionDenied
    );
    assert_eq!(tenants.adopted().len(), 1);
    let wrong_bound = gated_resolver
        .resolve(
            Some(&ClientWorkspace::Bound {
                root: wire(&project_root),
            }),
            Some("wrong-token"),
        )
        .unwrap_err();
    assert_eq!(
        wrong_bound.code,
        usagi_core::infrastructure::ipc::ErrorCode::PermissionDenied
    );
    assert_eq!(tenants.adopted().len(), 1);

    assert_eq!(
        gated_resolver
            .resolve(
                Some(&ClientWorkspace::Bound {
                    root: wire(&project_root),
                }),
                Some(auth_guard.token()),
            )
            .unwrap(),
        wire(&project_root)
    );
    assert_eq!(tenants.adopted().len(), 2);

    // Once it is open, everything below it resolves to it again — that is
    // ancestor matching, which this narrowing does not touch.
    for below in [
        project_root.join("crates/core"),
        project_root.join(".usagi/sessions/worker"),
    ] {
        assert_eq!(
            gated_resolver
                .resolve(Some(&ClientWorkspace::Bound { root: wire(&below) }), None)
                .unwrap(),
            wire(&project_root),
            "{below:?} did not resolve to the workspace that owns it"
        );
    }
    assert_eq!(tenants.adopted().len(), 2);
}

/// The real activity observer over a fixture data directory.
fn daemon_activity(
    data: &Path,
    root: &Path,
    generation: usagi_core::domain::id::DaemonGeneration,
    tenants: &Arc<TenantRegistry<FileWorkspaceFences, SystemTenantOpener>>,
) -> DaemonWorkspaceActivity {
    let children = Arc::new(SpawnedChildren::default());
    let metrics = Arc::new(TerminalPipelineMetrics::default());
    DaemonWorkspaceActivity {
        terminal: new_terminal_runtime(
            data,
            generation,
            root.to_path_buf(),
            DaemonPty::new(
                Arc::clone(&metrics),
                Arc::clone(&children),
                Arc::new(ShutdownRequest::new()),
            )
            .0,
            Arc::clone(tenants) as Workspaces,
            Arc::new(UserEnvironment::new(data.to_path_buf(), OpCli)),
            usagi_daemon::usecase::terminal_retention_ipc::SharedTerminalRetention::new(),
            &children,
            false,
            GENERIC_TERMINAL_LIMIT,
        )
        .unwrap(),
        agent: open_agent_runtime(
            data,
            generation,
            Arc::clone(tenants) as Workspaces,
            AgentPty::new(
                terminal_environment(),
                metrics,
                Arc::clone(&children),
                Arc::new(ShutdownRequest::new()),
            )
            .0,
            std::env::current_exe().unwrap(),
            Arc::new(UserEnvironment::new(data.to_path_buf(), OpCli)),
            usagi_daemon::usecase::terminal_retention_ipc::SharedTerminalRetention::new(),
            AgentConcurrencyGauge::default(),
            &children,
            RuntimeHydration::Empty,
            GENERIC_TERMINAL_LIMIT,
            Arc::new(AtomicBool::new(false)),
        )
        .unwrap(),
    }
}

/// The daemon-wide registries are keyed by session alone, so what they may
/// keep is every session this *data directory* knows — not the sessions of
/// the workspaces held right now. A workspace given back by retirement still
/// owns its sessions, and pruning against a set that lost them would delete
/// the user's own PR records for a workspace that is merely closed.
#[test]
fn a_closed_workspace_still_counts_as_owning_its_sessions() {
    let temporary = tempfile::tempdir_in("/tmp").unwrap();
    let data = temporary.path().join("data");
    let workspace = temporary.path().join("workspace");
    for directory in [&data, &workspace] {
        std::fs::create_dir_all(directory).unwrap();
    }
    let daemon_dir = data.join("daemon");
    ensure_private_dir_all(&daemon_dir).unwrap();
    let root = paths::canonical_workspace_root(&workspace).unwrap();
    let generation = usagi_core::domain::id::DaemonGeneration::new();
    let tenants = Arc::new(TenantRegistry::new(
        daemon_dir.clone(),
        FileWorkspaceFences {
            singleton: None,
            pid: std::process::id(),
        },
        SystemTenantOpener {
            data_home: data,
            generation,
        },
        DEFAULT_TENANT_LIMIT,
    ));

    // Nothing opened yet: no session is known, and the empty answer is a
    // fact rather than a read failure.
    assert_eq!(
        known_sessions(&daemon_dir),
        Some(std::collections::BTreeSet::new())
    );

    let tenant = tenants.adopt_initial(&root).unwrap();
    let session = {
        let mut runtime = tenant.runtime().lock().unwrap();
        let created = runtime
            .handle(
                usagi_core::infrastructure::ipc::SessionAction::Create,
                &usagi_core::domain::id::OperationId::new().to_string(),
                &serde_json::json!({"name": "kept"}),
            )
            .unwrap();
        serde_json::from_value::<SessionId>(created.body["sessions"][0]["session_id"].clone())
            .unwrap()
    };
    assert!(known_sessions(&daemon_dir).unwrap().contains(&session));

    // Giving the workspace back does not un-own its sessions: the lifecycle
    // document is still there, and it is the authority.
    drop(tenant);
    assert!(tenants.retire(&root));
    assert!(tenants.adopted().is_empty());
    assert!(known_sessions(&daemon_dir).unwrap().contains(&session));

    // A subtree that cannot be read is not "no sessions": pruning on a
    // partial view is exactly the deletion this guards against.
    std::fs::write(
        daemon_dir
            .join(paths::WORKSPACE_STATE_DIR)
            .join(paths::workspace_state_digest(&root))
            .join("sessions.json"),
        "not json",
    )
    .unwrap();
    assert_eq!(known_sessions(&daemon_dir), None);
}

/// A workspace with nothing left to do is given back, and one with work is
/// not. The observation fails closed on every side: a runtime that cannot be
/// read keeps its workspace, because keeping one costs a fence while
/// releasing a working one hands its worktrees to a second owner.
#[test]
fn an_idle_workspace_is_released_and_a_working_one_is_kept() {
    use usagi_daemon::usecase::tenant::WorkspaceActivity;

    let temporary = tempfile::tempdir_in("/tmp").unwrap();
    let data = temporary.path().join("data");
    let first = temporary.path().join("first");
    let second = temporary.path().join("second");
    for directory in [&data, &first, &second] {
        std::fs::create_dir_all(directory).unwrap();
    }
    let daemon_dir = data.join("daemon");
    ensure_private_dir_all(&daemon_dir).unwrap();
    let first_root = paths::canonical_workspace_root(&first).unwrap();
    let second_root = paths::canonical_workspace_root(&second).unwrap();
    let generation = usagi_core::domain::id::DaemonGeneration::new();
    let tenants = Arc::new(TenantRegistry::new(
        daemon_dir,
        FileWorkspaceFences {
            singleton: None,
            pid: std::process::id(),
        },
        SystemTenantOpener {
            data_home: data.clone(),
            generation,
        },
        DEFAULT_TENANT_LIMIT,
    ));
    let initial = tenants.adopt_initial(&first_root).unwrap();
    let adopted = tenants.adopt(&second_root).unwrap();

    // A fresh workspace has no runtime and no unfinished lifecycle work, so
    // the real observer reports it idle; a session mid-creation does not.
    let activity = daemon_activity(&data, &first_root, generation, &tenants);
    assert!(!activity.has_work(adopted.workspace_id(), adopted.runtime()));
    let lifecycle_operation = retain_unfinished_lifecycle(adopted.state_dir());
    assert!(activity.has_work(adopted.workspace_id(), adopted.runtime()));
    finish_lifecycle_operation(adopted.state_dir(), lifecycle_operation);
    assert!(!activity.has_work(adopted.workspace_id(), adopted.runtime()));

    // A handle held outside the registry keeps the workspace whatever the
    // observation says, so the sweep only sees it once the handle is gone.
    let now = chrono::Utc::now();
    let idle_for = chrono::Duration::zero();
    assert_eq!(
        tenants.retire_idle(&activity, now, idle_for),
        [] as [std::path::PathBuf; 0]
    );
    drop(adopted);

    // The worker gives it back and leaves the startup workspace alone.
    let shutdown = Arc::new(ShutdownRequest::new());
    spawn_tenant_retire_worker(
        Arc::clone(&tenants),
        activity,
        None,
        AdmissionGate::new(generation, GenerationRole::Active),
        Arc::clone(&shutdown),
        Duration::from_millis(5),
        Duration::ZERO,
    )
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while tenants.adopted().len() > 1 {
        assert!(
            Instant::now() < deadline,
            "the idle workspace was not released"
        );
        std::thread::yield_now();
    }
    assert_eq!(
        tenants
            .adopted()
            .iter()
            .map(|tenant| tenant.root().to_path_buf())
            .collect::<Vec<_>>(),
        vec![initial.root().to_path_buf()]
    );
    shutdown.request();
}

/// A generation that has handed its authority on gives its startup workspace
/// back — and not one moment earlier.
///
/// `serve` fences the workspace this process was started in for the whole
/// process, and a planned handoff leaves that process alive so its PTYs survive
/// the replacement. Until the fence went back with the authority, the departed
/// owner kept refusing the workspace to the new active generation — naming its
/// own pid as the owner hint — for as long as it lived.
///
/// The pre-commit barrier is not the handoff: it enters `draining` before the
/// registry commit and reopens to `active` for every handoff that never
/// commits. Releasing there would leave a generation that came back to `active`
/// without the workspace it was started in, and with its fence possibly taken.
#[test]
fn a_replaced_generation_gives_its_startup_workspace_back() {
    let temporary = tempfile::tempdir_in("/tmp").unwrap();
    let data = temporary.path().join("data");
    let workspace = temporary.path().join("workspace");
    for directory in [&data, &workspace] {
        std::fs::create_dir_all(directory).unwrap();
    }
    ensure_private_dir_all(&data.join("daemon")).unwrap();
    let root = paths::canonical_workspace_root(&workspace).unwrap();
    let generation = usagi_core::domain::id::DaemonGeneration::new();
    let tenants = Arc::new(TenantRegistry::new(
        data.join("daemon"),
        FileWorkspaceFences {
            singleton: None,
            pid: std::process::id(),
        },
        SystemTenantOpener {
            data_home: data.clone(),
            generation,
        },
        DEFAULT_TENANT_LIMIT,
    ));

    // What `serve` does: fence the startup workspace, then register the tenant
    // with the fence the process already holds.
    let held = Arc::new(workspace_fence(&root, 4242));
    assert_eq!(held.acquire().unwrap(), WorkspaceFenceOutcome::Acquired);
    let initial = InitialWorkspaceFence {
        root: root.clone(),
        fence: Arc::clone(&held),
    };
    let tenant = tenants.adopt_initial(&root).unwrap();
    let activity = daemon_activity(&data, &root, generation, &tenants);
    let refused = || WorkspaceFenceOutcome::Held {
        workspace: root.display().to_string(),
        owner: Some(4242),
    };

    // While this generation is the authority the workspace stays owned: an
    // unbound client is admitted against it, and a second daemon must not take a
    // workspace this one is still serving.
    let gate = AdmissionGate::new(generation, GenerationRole::Active);
    assert!(!release_initial_workspace(
        &tenants, &activity, &initial, &gate
    ));
    assert_eq!(
        impatient_workspace_fence(&root, 5252).acquire().unwrap(),
        refused()
    );

    // The pre-commit barrier: `draining`, but the handoff is not durable yet.
    gate.close(LeaseClass::ActiveControl);
    gate.await_drain(LeaseClass::ActiveControl).unwrap();
    gate.enter_draining().unwrap();
    assert_eq!(gate.role(), GenerationRole::Draining);
    assert!(!release_initial_workspace(
        &tenants, &activity, &initial, &gate
    ));
    assert_eq!(
        impatient_workspace_fence(&root, 5252).acquire().unwrap(),
        refused()
    );

    // That handoff failed: the authority — and its workspace — come back.
    gate.abort_draining().unwrap();
    assert!(!release_initial_workspace(
        &tenants, &activity, &initial, &gate
    ));
    assert!(tenants.tenant(&root).is_some());

    // Committed: the tenant goes and the fence goes with it, so the next daemon
    // acquires the workspace and publishes its own owner hint.
    gate.close(LeaseClass::ActiveControl);
    gate.await_drain(LeaseClass::ActiveControl).unwrap();
    gate.enter_draining().unwrap();
    gate.confirm_draining();
    assert!(release_initial_workspace(
        &tenants, &activity, &initial, &gate
    ));
    assert!(tenants.adopted().is_empty());
    assert!(held.held.lock().unwrap().is_none());
    let successor = workspace_fence(&root, 5252);
    assert_eq!(
        successor.acquire().unwrap(),
        WorkspaceFenceOutcome::Acquired
    );

    // At most once: the entry is gone, so a later tick releases nothing and
    // cannot disturb the owner that took over.
    assert!(!release_initial_workspace(
        &tenants, &activity, &initial, &gate
    ));
    assert_eq!(tenant.root(), root);
}

/// Work of its own keeps the startup workspace even after the handoff: a
/// replaced generation still serves the runtimes it owns, and giving the
/// workspace back would hand those worktrees to a second owner. An observation
/// that cannot be made counts as work, like everywhere else.
#[test]
fn a_replaced_generation_keeps_a_startup_workspace_that_is_still_working() {
    let temporary = tempfile::tempdir_in("/tmp").unwrap();
    let data = temporary.path().join("data");
    let workspace = temporary.path().join("workspace");
    for directory in [&data, &workspace] {
        std::fs::create_dir_all(directory).unwrap();
    }
    ensure_private_dir_all(&data.join("daemon")).unwrap();
    let root = paths::canonical_workspace_root(&workspace).unwrap();
    let generation = usagi_core::domain::id::DaemonGeneration::new();
    let tenants = Arc::new(TenantRegistry::new(
        data.join("daemon"),
        FileWorkspaceFences {
            singleton: None,
            pid: std::process::id(),
        },
        SystemTenantOpener {
            data_home: data.clone(),
            generation,
        },
        DEFAULT_TENANT_LIMIT,
    ));
    let held = Arc::new(workspace_fence(&root, 4242));
    assert_eq!(held.acquire().unwrap(), WorkspaceFenceOutcome::Acquired);
    let initial = InitialWorkspaceFence {
        root: root.clone(),
        fence: Arc::clone(&held),
    };
    let tenant = tenants.adopt_initial(&root).unwrap();
    let activity = daemon_activity(&data, &root, generation, &tenants);
    let gate = AdmissionGate::new(generation, GenerationRole::Draining);
    gate.confirm_draining();
    assert!(gate.handed_off());

    // An unfinished session operation keeps its workspace in custody.
    let lifecycle_operation = retain_unfinished_lifecycle(tenant.state_dir());
    assert!(!release_initial_workspace(
        &tenants, &activity, &initial, &gate
    ));
    assert!(held.held.lock().unwrap().is_some());
    assert_eq!(
        impatient_workspace_fence(&root, 5252).acquire().unwrap(),
        WorkspaceFenceOutcome::Held {
            workspace: root.display().to_string(),
            owner: Some(4242),
        }
    );

    finish_lifecycle_operation(tenant.state_dir(), lifecycle_operation);

    // An observation that cannot be made is work too: a lifecycle runtime whose
    // lock is poisoned keeps the workspace rather than releasing it on an
    // unknown state.
    let poisoned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _guard = tenant.runtime().lock().unwrap();
        panic!("a reader panicked while holding the lifecycle runtime");
    }));
    assert!(poisoned.is_err());
    assert!(!release_initial_workspace(
        &tenants, &activity, &initial, &gate
    ));
    assert!(held.held.lock().unwrap().is_some());
    assert_eq!(
        impatient_workspace_fence(&root, 5252).acquire().unwrap(),
        WorkspaceFenceOutcome::Held {
            workspace: root.display().to_string(),
            owner: Some(4242),
        }
    );
}

/// A generation that has handed off answers for the workspaces it knows and
/// opens no further one.
///
/// It stays reachable: clients address it over its own socket to read the
/// terminals it still owns, and their handshake declares their own cwd while
/// doing so. Adopting a workspace there would fence its worktrees with a process
/// that will never serve them — the same standing refusal its startup workspace
/// produced until it was given back. The startup root keeps answering even after
/// the release, because a handoff may only begin when every participant can
/// still reach the draining generation.
#[test]
fn a_replaced_generation_answers_for_what_it_knows_and_opens_nothing_new() {
    use usagi_core::infrastructure::ipc::WorkspaceResolver;

    let temporary = tempfile::tempdir_in("/tmp").unwrap();
    let data = temporary.path().join("data");
    let held = temporary.path().join("held");
    let fresh = temporary.path().join("fresh");
    for directory in [&data, &held, &fresh] {
        std::fs::create_dir_all(directory).unwrap();
    }
    let daemon_dir = data.join("daemon");
    ensure_private_dir_all(&daemon_dir).unwrap();
    let held_root = paths::canonical_workspace_root(&held).unwrap();
    let fresh_root = paths::canonical_workspace_root(&fresh).unwrap();
    let generation = usagi_core::domain::id::DaemonGeneration::new();
    let tenants = Arc::new(TenantRegistry::new(
        daemon_dir.clone(),
        FileWorkspaceFences {
            singleton: None,
            pid: std::process::id(),
        },
        SystemTenantOpener {
            data_home: data.clone(),
            generation,
        },
        DEFAULT_TENANT_LIMIT,
    ));
    let initial = tenants.adopt_initial(&held_root).unwrap();
    let workspaces: Workspaces = tenants.clone();
    let gate = AdmissionGate::new(generation, GenerationRole::Draining);
    gate.confirm_draining();
    let resolver = TenantWorkspaces {
        tenants: Arc::clone(&tenants),
        daemon_dir,
        initial: held_root.clone(),
        gate,
        expected_client_auth: None,
    };
    let wire = |root: &Path| paths::wire_workspace_root(root);
    let inside = ClientWorkspace::Bound {
        root: wire(&held_root.join(".usagi/sessions/live")),
    };
    let selected = ClientWorkspace::Selected {
        root: wire(&held_root),
    };

    // What it holds still answers, by either declaration.
    assert_eq!(
        resolver.resolve(Some(&selected), None).unwrap(),
        wire(&held_root)
    );
    assert_eq!(
        resolver.resolve(Some(&inside), None).unwrap(),
        wire(&held_root)
    );

    // A workspace it does not hold is refused rather than fenced, whether the
    // client selected it or is merely standing in it.
    for declared in [
        ClientWorkspace::Selected {
            root: wire(&fresh_root),
        },
        ClientWorkspace::Bound {
            root: wire(&fresh_root),
        },
    ] {
        let refusal = resolver.resolve(Some(&declared), None).unwrap_err();
        assert!(usagi_core::infrastructure::ipc::is_workspace_mismatch(
            &refusal
        ));
        assert!(
            refusal.message.contains("replaced"),
            "the refusal says which daemon to ask instead: {}",
            refusal.message
        );
    }
    assert_eq!(tenants.adopted().len(), 1);

    // After the startup workspace is given back, the clients that reach this
    // generation for the terminals it still owns keep resolving — through the
    // handle it retained, never by taking the fence again.
    assert!(tenants.retire(&held_root));
    assert!(tenants.adopted().is_empty());
    assert_eq!(
        resolver.resolve(Some(&selected), None).unwrap(),
        wire(&held_root)
    );
    assert_eq!(
        resolver.resolve(Some(&inside), None).unwrap(),
        wire(&held_root)
    );
    assert!(tenants.adopted().is_empty());
    for declared in [&inside, &selected] {
        let bound = connection_workspace(&workspaces, &initial, Some(declared))
            .expect("the retained startup workspace still answers");
        assert_eq!(bound.tenant.root(), held_root);
    }

    // Retaining the startup handle must never entitle a replacement project
    // at the same path to use this generation's terminals.
    std::fs::rename(&held_root, temporary.path().join("prior")).unwrap();
    std::fs::create_dir(&held_root).unwrap();
    for declared in [&selected, &inside] {
        let refusal = resolver.resolve(Some(declared), None).unwrap_err();
        assert!(refusal.message.contains("Open → Ctrl-X"));
        assert!(connection_workspace(&workspaces, &initial, Some(declared)).is_none());
    }
}

/// An observation that cannot be made keeps the workspace.
#[test]
fn an_unreadable_runtime_keeps_its_workspace() {
    use usagi_daemon::usecase::tenant::WorkspaceActivity;

    let temporary = tempfile::tempdir_in("/tmp").unwrap();
    let data = temporary.path().join("data");
    let workspace = temporary.path().join("workspace");
    for directory in [&data, &workspace] {
        std::fs::create_dir_all(directory).unwrap();
    }
    ensure_private_dir_all(&data.join("daemon")).unwrap();
    let generation = usagi_core::domain::id::DaemonGeneration::new();
    let root = paths::canonical_workspace_root(&workspace).unwrap();
    let tenants = Arc::new(TenantRegistry::new(
        data.join("daemon"),
        FileWorkspaceFences {
            singleton: None,
            pid: std::process::id(),
        },
        SystemTenantOpener {
            data_home: data.clone(),
            generation,
        },
        DEFAULT_TENANT_LIMIT,
    ));
    let tenant = tenants.adopt_initial(&root).unwrap();
    let activity = daemon_activity(&data, &root, generation, &tenants);
    assert!(!activity.has_work(tenant.workspace_id(), tenant.runtime()));

    // A lifecycle runtime whose lock is poisoned cannot be read, so the
    // workspace is kept rather than released on an unknown state.
    let poisoned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _guard = tenant.runtime().lock().unwrap();
        panic!("a reader panicked while holding the lifecycle runtime");
    }));
    assert!(poisoned.is_err());
    assert!(activity.has_work(tenant.workspace_id(), tenant.runtime()));
}

#[test]
#[allow(clippy::too_many_lines)] // Every declaration and refusal in one flow.
fn the_handshake_resolves_a_selected_workspace_by_adopting_it() {
    use usagi_core::infrastructure::ipc::WorkspaceResolver;

    let temporary = tempfile::tempdir_in("/tmp").unwrap();
    let data = temporary.path().join("data");
    let first = temporary.path().join("first");
    let second = temporary.path().join("second");
    for directory in [&data, &first, &second] {
        std::fs::create_dir_all(directory).unwrap();
    }
    let daemon_dir = data.join("daemon");
    let first_root = paths::canonical_workspace_root(&first).unwrap();
    let second_root = paths::canonical_workspace_root(&second).unwrap();
    let generation = usagi_core::domain::id::DaemonGeneration::new();
    let tenants = Arc::new(TenantRegistry::new(
        daemon_dir.clone(),
        FileWorkspaceFences {
            singleton: None,
            pid: std::process::id(),
        },
        SystemTenantOpener {
            data_home: data,
            generation,
        },
        DEFAULT_TENANT_LIMIT,
    ));
    let initial = tenants.adopt_initial(&first_root).unwrap();
    let workspaces: Workspaces = tenants.clone();
    let resolver = TenantWorkspaces {
        tenants: Arc::clone(&tenants),
        daemon_dir,
        initial: first_root.clone(),
        gate: AdmissionGate::new(generation, GenerationRole::Active),
        expected_client_auth: None,
    };
    let wire = |root: &Path| paths::wire_workspace_root(root);

    // A client that names no workspace is answered with the one this process
    // started in: it reads no workspace state either way.
    for declared in [None, Some(ClientWorkspace::Unbound)] {
        assert_eq!(
            resolver.resolve(declared.as_ref(), None).unwrap(),
            wire(&first_root)
        );
    }

    // Selecting a workspace this daemon has never seen adopts it, and the
    // second selection is the same tenant rather than a second adoption.
    let selected = ClientWorkspace::Selected {
        root: wire(&second_root),
    };
    assert_eq!(
        resolver.resolve(Some(&selected), None).unwrap(),
        wire(&second_root)
    );
    assert_eq!(
        resolver.resolve(Some(&selected), None).unwrap(),
        wire(&second_root)
    );
    assert_eq!(tenants.adopted().len(), 2);

    // A bound client resolves to the workspace containing it, including from
    // a path that no longer exists — a worktree its own teardown removed.
    for candidate in [
        second_root.clone(),
        second_root.join(".usagi/sessions/gone"),
    ] {
        let bound = ClientWorkspace::Bound {
            root: wire(&candidate),
        };
        assert_eq!(
            resolver.resolve(Some(&bound), None).unwrap(),
            wire(&second_root)
        );
    }

    // A selected root that does not resolve on this machine is refused, and
    // nothing is adopted for it.
    let refusal = resolver
        .resolve(
            Some(&ClientWorkspace::Selected {
                root: wire(&temporary.path().join("absent")),
            }),
            None,
        )
        .unwrap_err();
    assert!(usagi_core::infrastructure::ipc::is_workspace_mismatch(
        &refusal
    ));
    assert_eq!(tenants.adopted().len(), 2);

    // A workspace this data directory has opened before keeps answering for
    // the clients inside it, even once it has been given back: its state
    // subtree records the root, so the resolution adopts it again. Without
    // this, a workspace that idled out of tenancy would refuse the very CLI
    // and MCP clients running in it.
    assert!(tenants.retire(&second_root));
    let inside = ClientWorkspace::Bound {
        root: wire(&second_root.join("nested")),
    };
    assert_eq!(
        resolver.resolve(Some(&inside), None).unwrap(),
        wire(&second_root)
    );
    assert!(
        tenants.tenant(&second_root).is_some(),
        "resolving a known workspace adopts it again"
    );

    // The connection binds the workspace its handshake settled on.
    for (declared, expected) in [
        (None, first_root.clone()),
        (Some(ClientWorkspace::Unbound), first_root),
        (Some(selected.clone()), second_root.clone()),
        (
            Some(ClientWorkspace::Bound {
                root: wire(&second_root.join("nested")),
            }),
            second_root.clone(),
        ),
    ] {
        let bound = connection_workspace(&workspaces, &initial, declared.as_ref())
            .expect("the handshake resolved this workspace");
        assert_eq!(bound.tenant.root(), expected);
    }

    // A workspace retired between the handshake and the lookup closes the
    // connection instead of serving another workspace's state.
    assert!(tenants.retire(&second_root));
    assert!(connection_workspace(&workspaces, &initial, Some(&selected)).is_none());
}

#[test]
fn workspace_replacement_is_refused_before_a_new_fence_or_parent_fallback() {
    use usagi_core::infrastructure::ipc::WorkspaceResolver;

    let temporary = tempfile::tempdir().unwrap();
    let data = temporary.path().join("data");
    let daemon = data.join("daemon");
    let parent = temporary.path().canonicalize().unwrap().join("outer");
    let root = parent.join("project");
    std::fs::create_dir_all(&root).unwrap();
    let generation = usagi_core::domain::id::DaemonGeneration::new();
    let tenants = Arc::new(TenantRegistry::new(
        daemon.clone(),
        FileWorkspaceFences {
            singleton: None,
            pid: std::process::id(),
        },
        SystemTenantOpener {
            data_home: data,
            generation,
        },
        DEFAULT_TENANT_LIMIT,
    ));
    let initial = tenants.adopt_initial(&parent).unwrap();
    let workspaces: Workspaces = tenants.clone();
    let resolver = TenantWorkspaces {
        tenants: Arc::clone(&tenants),
        daemon_dir: daemon.clone(),
        initial: parent,
        gate: AdmissionGate::new(generation, GenerationRole::Active),
        expected_client_auth: None,
    };
    let selected = ClientWorkspace::Selected {
        root: paths::wire_workspace_root(&root),
    };
    let bound = ClientWorkspace::Bound {
        root: paths::wire_workspace_root(root.join("src")),
    };
    resolver.resolve(Some(&selected), None).unwrap();
    std::fs::rename(&root, temporary.path().join("old")).unwrap();
    std::fs::create_dir_all(root.join("src")).unwrap();

    for retained in [true, false] {
        if !retained {
            assert!(tenants.retire(&root));
        }
        assert_eq!(workspaces.all().len(), 1);
        for declared in [&selected, &bound] {
            let refusal = resolver.resolve(Some(declared), None).unwrap_err();
            assert!(usagi_core::infrastructure::ipc::is_workspace_mismatch(
                &refusal
            ));
            assert!(refusal.message.contains("Open → Ctrl-X"));
            assert!(connection_workspace(&workspaces, &initial, Some(declared)).is_none());
        }
    }
    assert!(
        bound_workspace_root(&daemon, &root)
            .unwrap_err()
            .to_string()
            .contains("Ctrl-X")
    );
    assert!(!root.join(".usagi").exists());
}

#[test]
fn the_fence_factory_owns_one_workspace_per_root() {
    let first = tempfile::tempdir_in("/tmp").unwrap();
    let second = tempfile::tempdir_in("/tmp").unwrap();
    let fences = FileWorkspaceFences {
        singleton: None,
        pid: 4242,
    };

    // Each root gets its own fence node, so owning one workspace never
    // implies owning another.
    let held = fences.fence_for(first.path());
    assert_eq!(held.acquire().unwrap(), WorkspaceFenceOutcome::Acquired);
    assert_eq!(
        fences.fence_for(second.path()).acquire().unwrap(),
        WorkspaceFenceOutcome::Acquired
    );

    // A second owner of the same root is refused and names the holder, which
    // is what lets one workspace be refused without disturbing the rest.
    let contender = std::thread::spawn({
        let root = first.path().to_path_buf();
        move || {
            FileWorkspaceFences {
                singleton: None,
                pid: 5252,
            }
            .fence_for(&root)
            .acquire()
        }
    })
    .join()
    .unwrap()
    .unwrap();
    assert_eq!(
        contender,
        WorkspaceFenceOutcome::Held {
            workspace: first.path().display().to_string(),
            owner: Some(4242),
        }
    );
}

#[test]
fn workspace_state_resolution_reports_every_failure_it_can_meet() {
    let workspace = tempfile::tempdir_in("/tmp").unwrap();
    let canonical = paths::canonical_workspace_root(workspace.path()).unwrap();
    let daemon = workspace.path().join("data/daemon");
    ensure_private_dir_all(&daemon).unwrap();

    // A legacy document that cannot be parsed names the workspace this
    // daemon would otherwise adopt, so the start fails instead of adopting
    // the startup directory in its place.
    let legacy = daemon.join("sessions.json");
    std::fs::write(&legacy, "not json").unwrap();
    let error = bound_workspace_root(&daemon, workspace.path()).unwrap_err();
    assert!(error.to_string().contains("sessions.json"), "{error}");
    std::fs::remove_file(&legacy).unwrap();

    // A container that cannot be enumerated is reported rather than read as
    // "no workspace has been adopted", which would adopt a second subtree
    // for a workspace that already owns one.
    let container = daemon.join(paths::WORKSPACE_STATE_DIR);
    std::fs::write(&container, "").unwrap();
    for error in [
        bound_workspace_root(&daemon, workspace.path()).unwrap_err(),
        standby_workspace_state_dir(&daemon, &canonical).unwrap_err(),
    ] {
        assert!(error.to_string().contains("could not"), "{error}");
    }
}

#[test]
fn bound_workspace_root_migrates_a_legacy_document_and_prefers_the_adopted_owner() {
    let workspace = tempfile::tempdir_in("/tmp").unwrap();
    let canonical = paths::canonical_workspace_root(workspace.path()).unwrap();
    let daemon = workspace.path().join("data/daemon");
    ensure_private_dir_all(&daemon).unwrap();

    // A data directory written before workspace subtrees existed keeps its
    // lifecycle document beside the locator. The first resolution moves it
    // into the subtree of the workspace it names, and binds that workspace.
    let legacy = daemon.join("sessions.json");
    std::fs::write(
        &legacy,
        format!(
            r#"{{"repository_root":{:?},"state":{{"format":"usagi-workspace-lifecycle","version":{{"major":2,"minor":0}},"workspace_id":"543166c9-3923-4086-b3c9-05a69a66550c","state_revision":0,"sessions":[],"operations":[],"updated_at":"2026-08-20T23:22:45.487133Z"}}}}"#,
            canonical.to_str().unwrap()
        ),
    )
    .unwrap();

    let subdirectory = workspace.path().join("nested/deeper");
    std::fs::create_dir_all(&subdirectory).unwrap();
    assert_eq!(
        bound_workspace_root(&daemon, &subdirectory).unwrap(),
        canonical
    );
    assert!(!legacy.exists());
    let state_dir = workspace_state::resolve(&daemon, &canonical)
        .unwrap()
        .dir()
        .to_path_buf();
    assert!(state_dir.join("sessions.json").is_file());

    // A subdirectory of an adopted workspace resolves to the workspace, so a
    // daemon started there fences what it will actually own rather than
    // adopting the subdirectory as a second workspace.
    assert_eq!(
        standby_workspace_state_dir(&daemon, &canonical).unwrap(),
        state_dir
    );
    let unadopted = tempfile::tempdir_in("/tmp").unwrap();
    assert_eq!(
        standby_workspace_state_dir(
            &daemon,
            &paths::canonical_workspace_root(unadopted.path()).unwrap(),
        )
        .unwrap(),
        state_dir,
        "a machine-wide restart falls back to durable state instead of its cwd"
    );
}

#[test]
fn standby_workspace_selection_skips_partial_adoptions_and_rejects_corruption() {
    let temporary = tempfile::tempdir_in("/tmp").unwrap();
    let daemon = temporary.path().join("data/daemon");
    ensure_private_dir_all(&daemon).unwrap();

    // `resolve` publishes root.json before the tenant opener initializes
    // sessions.json. A failed open can leave exactly this partial subtree,
    // and it must not shadow an initialized workspace during replacement.
    let partial_root = temporary.path().join("a-partial");
    let initialized_root = temporary.path().join("z-initialized");
    std::fs::create_dir_all(&partial_root).unwrap();
    std::fs::create_dir_all(&initialized_root).unwrap();
    let partial_root = paths::canonical_workspace_root(&partial_root).unwrap();
    let initialized_root = paths::canonical_workspace_root(&initialized_root).unwrap();
    workspace_state::resolve(&daemon, &partial_root).unwrap();
    let initialized = workspace_state::resolve(&daemon, &initialized_root).unwrap();
    drop(
        open_session_runtime(
            initialized_root,
            initialized.dir(),
            temporary.path(),
            usagi_core::domain::id::DaemonGeneration::new(),
        )
        .unwrap(),
    );
    assert_eq!(
        standby_workspace_state_dir(&daemon, &partial_root).unwrap(),
        initialized.dir(),
        "an absent sessions.json is skipped even when the cwd names that subtree"
    );

    // A present node with the wrong type is corruption, not another miss
    // that may be hidden by selecting a different workspace.
    let corrupt_root = temporary.path().join("0-corrupt");
    std::fs::create_dir_all(&corrupt_root).unwrap();
    let corrupt_root = paths::canonical_workspace_root(&corrupt_root).unwrap();
    let corrupt = workspace_state::resolve(&daemon, &corrupt_root).unwrap();
    std::fs::create_dir(corrupt.dir().join("sessions.json")).unwrap();
    assert_eq!(
        standby_workspace_state_dir(&daemon, temporary.path())
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::InvalidData
    );

    // Metadata failures other than absence also remain errors. A plain file
    // used as the state directory produces NotADirectory on every Unix host.
    let not_directory = temporary.path().join("not-directory");
    std::fs::write(&not_directory, "not a directory").unwrap();
    assert_ne!(
        lifecycle_state_initialized(&not_directory)
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::NotFound
    );
}

pub(super) fn daemon_restart_plan(workspace: WorkspaceId) -> DaemonRestartAgentPlan {
    let session = SessionId::new();
    let runtime_id = AgentRuntimeId::new();
    let terminal = TerminalRef {
        daemon_generation: DaemonGeneration::new(),
        terminal_id: TerminalId::new(),
        workspace_id: workspace,
        session_id: Some(session),
        worktree_id: WorktreeId::new(),
    };
    DaemonRestartAgentPlan {
        agents: vec![DaemonRestartAgent {
            runtime: AgentRuntimeRef::new(runtime_id, terminal.clone(), Some(session)).unwrap(),
            target: AgentResumeTarget {
                continuation: usagi_core::domain::id::AgentContinuationRef::new(),
                source: usagi_core::domain::id::AgentResumeSourceId::new(),
                workspace_id: workspace,
                session_id: Some(session),
                worktree_id: terminal.worktree_id,
                runtime_id,
                adapter_revision: 1,
            },
            profile_id: AgentProfileId::new("codex").unwrap(),
            expected_revision: 2,
            phase: usagi_core::domain::session_lifecycle::AgentPhase::Waiting,
        }],
    }
}

#[test]
fn pending_daemon_agent_restart_round_trips_and_clears_only_its_operation() {
    let workspace = tempfile::tempdir_in("/tmp").unwrap();
    let root = paths::canonical_workspace_root(workspace.path()).unwrap();
    let data = workspace.path().join("data");
    ensure_private_dir_all(&data.join("daemon")).unwrap();
    let operation = OperationId("restart-operation".to_owned());
    let pending = PendingDaemonAgentRestart::new(
        &operation,
        DaemonGeneration::new(),
        root,
        &daemon_restart_plan(WorkspaceId::new()),
    );
    assert!(pending.agents[0].continue_work);
    let mut legacy = serde_json::to_value(&pending).unwrap();
    legacy["agents"][0]
        .as_object_mut()
        .unwrap()
        .remove("continue_work");
    let legacy: PendingDaemonAgentRestart = serde_json::from_value(legacy).unwrap();
    assert!(!legacy.agents[0].continue_work);

    write_pending_daemon_agent_restart(&data, &pending).unwrap();
    assert_eq!(
        read_pending_daemon_agent_restart(&data).unwrap(),
        Some(pending)
    );
    assert!(!clear_pending_daemon_agent_restart(&data, "other-operation").unwrap());
    let intent = super::restart_intent::RestartIntent::new(
        &operation.0,
        &daemon_restart_plan(WorkspaceId::new()),
    )
    .unwrap();
    let intent_path = data.join("daemon/agent-restart-intent.json");
    std::fs::create_dir(&intent_path).unwrap();
    assert!(clear_pending_daemon_agent_restart(&data, &operation.0).is_err());
    assert!(pending_daemon_agent_restart_path(&data).is_file());
    std::fs::remove_dir(&intent_path).unwrap();
    super::restart_intent::write(&data, &intent).unwrap();
    assert!(clear_pending_daemon_agent_restart(&data, &operation.0).unwrap());
    assert!(!intent_path.exists());
    assert!(!clear_pending_daemon_agent_restart(&data, &operation.0).unwrap());
}

#[test]
fn a_new_restart_does_not_replace_an_unfinished_recovery_transaction() {
    let directory = tempfile::tempdir().unwrap();
    let plan = daemon_restart_plan(WorkspaceId::new());
    let first = PendingDaemonAgentRestart::new(
        &OperationId("first-restart".to_owned()),
        plan.agents[0].runtime.terminal.daemon_generation,
        directory.path().to_path_buf(),
        &plan,
    );
    let next = PendingDaemonAgentRestart::new(
        &OperationId("next-restart".to_owned()),
        first.from_generation,
        directory.path().to_path_buf(),
        &plan,
    );
    write_pending_daemon_agent_restart(directory.path(), &first).unwrap();
    assert_eq!(
        write_pending_daemon_agent_restart(directory.path(), &next)
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::WouldBlock
    );
    assert_eq!(
        read_pending_daemon_agent_restart(directory.path()).unwrap(),
        Some(first)
    );
}

#[test]
fn restart_progress_does_not_regress_recreate_or_replace_completed_custody() {
    use super::agent::update_pending_daemon_agent_restart;

    let directory = tempfile::tempdir().unwrap();
    let data = directory.path();
    let plan = daemon_restart_plan(WorkspaceId::new());
    let mut pending = PendingDaemonAgentRestart::new(
        &OperationId("first-restart".to_owned()),
        plan.agents[0].runtime.terminal.daemon_generation,
        data.to_path_buf(),
        &plan,
    );
    assert!(!update_pending_daemon_agent_restart(data, &mut pending).unwrap());
    assert!(!pending_daemon_agent_restart_path(data).exists());
    write_pending_daemon_agent_restart(data, &pending).unwrap();
    let mut stale = pending.clone();
    pending.agents[0].completed = true;
    pending.agents[0].continue_work = false;
    assert!(update_pending_daemon_agent_restart(data, &mut pending).unwrap());
    assert!(update_pending_daemon_agent_restart(data, &mut stale).unwrap());
    assert_eq!(stale, pending, "late progress preserves completed items");
    assert!(clear_pending_daemon_agent_restart(data, &pending.operation_id).unwrap());
    assert!(!update_pending_daemon_agent_restart(data, &mut stale).unwrap());
    assert!(!pending_daemon_agent_restart_path(data).exists());

    let next = PendingDaemonAgentRestart::new(
        &OperationId("next-restart".to_owned()),
        pending.from_generation,
        data.to_path_buf(),
        &plan,
    );
    write_pending_daemon_agent_restart(data, &next).unwrap();
    assert!(!update_pending_daemon_agent_restart(data, &mut stale).unwrap());
    assert!(!clear_pending_daemon_agent_restart(data, &pending.operation_id).unwrap());
    assert_eq!(read_pending_daemon_agent_restart(data).unwrap(), Some(next));
}

#[test]
fn restart_progress_cannot_change_the_durable_source_selection() {
    use super::agent::update_pending_daemon_agent_restart;

    let directory = tempfile::tempdir().unwrap();
    let data = directory.path();
    let plan = daemon_restart_plan(WorkspaceId::new());
    let pending = PendingDaemonAgentRestart::new(
        &OperationId("restart".to_owned()),
        plan.agents[0].runtime.terminal.daemon_generation,
        data.to_path_buf(),
        &plan,
    );
    write_pending_daemon_agent_restart(data, &pending).unwrap();
    let additional = PendingDaemonAgentRestart::new(
        &OperationId("additional".to_owned()),
        pending.from_generation,
        data.to_path_buf(),
        &daemon_restart_plan(WorkspaceId::new()),
    )
    .agents
    .remove(0);
    for mutation in 0..5 {
        let mut changed = pending.clone();
        match mutation {
            0 => changed.from_generation = DaemonGeneration::new(),
            1 => changed.workspace_root = data.join("different-root"),
            2 => changed.agents.push(additional.clone()),
            3 => {
                changed.agents[0].agent.target.source =
                    usagi_core::domain::id::AgentResumeSourceId::new();
            }
            _ => {
                changed.agents[0].resume_operation_id =
                    usagi_core::domain::id::OperationId::new().to_string();
            }
        }
        assert_eq!(
            update_pending_daemon_agent_restart(data, &mut changed)
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::InvalidData
        );
        assert_eq!(
            read_pending_daemon_agent_restart(data).unwrap().as_ref(),
            Some(&pending)
        );
    }
    let mut empty = pending.clone();
    empty.operation_id.clear();
    assert!(update_pending_daemon_agent_restart(data, &mut empty).is_err());
    std::fs::write(pending_daemon_agent_restart_path(data), b"not JSON").unwrap();
    assert!(update_pending_daemon_agent_restart(data, &mut pending.clone()).is_err());
}

#[test]
fn restart_mutation_lock_covers_staging_progress_and_completion() {
    use super::agent::update_pending_daemon_agent_restart;
    use fs2::FileExt as _;

    let directory = tempfile::tempdir().unwrap();
    let data = directory.path();
    let plan = daemon_restart_plan(WorkspaceId::new());
    let pending = PendingDaemonAgentRestart::new(
        &OperationId("restart".to_owned()),
        plan.agents[0].runtime.terminal.daemon_generation,
        data.to_path_buf(),
        &plan,
    );
    write_pending_daemon_agent_restart(data, &pending).unwrap();
    let lock_path = data.join("daemon/agent-restart.lock");
    let holder = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&lock_path)
        .unwrap();
    holder.lock_exclusive().unwrap();
    assert!(write_pending_daemon_agent_restart(data, &pending).is_err());
    assert!(update_pending_daemon_agent_restart(data, &mut pending.clone()).is_err());
    assert!(clear_pending_daemon_agent_restart(data, &pending.operation_id).is_err());
    assert_eq!(
        read_pending_daemon_agent_restart(data).unwrap().as_ref(),
        Some(&pending)
    );
    drop(holder);
    assert!(clear_pending_daemon_agent_restart(data, &pending.operation_id).unwrap());
    let holder = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&lock_path)
        .unwrap();
    holder.lock_exclusive().unwrap();
    assert!(write_pending_daemon_agent_restart(data, &pending).is_err());
    assert!(!pending_daemon_agent_restart_path(data).exists());
    drop(holder);
    std::fs::remove_file(&lock_path).unwrap();
    std::fs::create_dir(lock_path).unwrap();
    assert!(update_pending_daemon_agent_restart(data, &mut pending.clone()).is_err());
}

#[test]
fn restart_progress_persistence_reports_atomic_write_failure() {
    let directory = tempfile::tempdir_in("/tmp").unwrap();
    let data = directory.path();
    ensure_private_dir_all(&data.join("daemon")).unwrap();
    std::fs::create_dir(pending_daemon_agent_restart_path(data)).unwrap();
    let pending = PendingDaemonAgentRestart::new(
        &OperationId("restart".to_owned()),
        DaemonGeneration::new(),
        data.to_path_buf(),
        &daemon_restart_plan(WorkspaceId::new()),
    );
    assert!(super::agent::persist_pending_restart(data, &pending).is_err());
}

#[test]
fn daemon_restart_continues_only_interrupted_work() {
    use usagi_core::domain::session_lifecycle::AgentPhase;
    for phase in [
        AgentPhase::Ready,
        AgentPhase::Running,
        AgentPhase::Waiting,
        AgentPhase::Ended,
    ] {
        let mut plan = daemon_restart_plan(WorkspaceId::new());
        plan.agents[0].phase = phase;
        let pending = PendingDaemonAgentRestart::new(
            &OperationId("restart".to_owned()),
            DaemonGeneration::new(),
            PathBuf::from("/unused"),
            &plan,
        );
        assert_eq!(
            pending.agents[0].continue_work,
            matches!(phase, AgentPhase::Running | AgentPhase::Waiting)
        );
    }
}

#[test]
fn planned_agent_workspace_is_resolved_by_durable_identity() {
    let temporary = tempfile::tempdir_in("/tmp").unwrap();
    let root = temporary.path().join("workspace");
    std::fs::create_dir_all(&root).unwrap();
    let root = paths::canonical_workspace_root(&root).unwrap();
    let data = temporary.path().join("data");
    let daemon = data.join("daemon");
    ensure_private_dir_all(&daemon).unwrap();
    let workspace = WorkspaceId::new();
    let state = workspace_state::resolve(&daemon, &root).unwrap();
    usagi_core::infrastructure::store::lifecycle::DaemonLifecycleStore::new(state.dir())
        .initialize(
            &usagi_core::domain::session_lifecycle::WorkspaceLifecycleState::new(
                workspace,
                chrono::Utc::now(),
            ),
            &root,
        )
        .unwrap();

    assert_eq!(
        planned_agent_workspace_root(&data, &daemon_restart_plan(workspace)).unwrap(),
        Some(root)
    );
    assert!(
        planned_agent_workspace_root(&data, &daemon_restart_plan(WorkspaceId::new()))
            .unwrap_err()
            .to_string()
            .contains("not present")
    );
    assert_eq!(
        planned_agent_workspace_root(&data, &DaemonRestartAgentPlan { agents: Vec::new() })
            .unwrap(),
        None
    );
}

#[test]
fn completed_restart_workspaces_can_disappear_without_blocking_remaining_recovery() {
    let temporary = tempfile::tempdir_in("/tmp").unwrap();
    let data = temporary.path().join("data");
    let daemon = data.join("daemon");
    ensure_private_dir_all(&daemon).unwrap();
    let first = temporary.path().join("first");
    let second = temporary.path().join("second");
    std::fs::create_dir(&first).unwrap();
    std::fs::create_dir(&second).unwrap();
    let first = paths::canonical_workspace_root(&first).unwrap();
    let second = paths::canonical_workspace_root(&second).unwrap();
    let first_workspace = WorkspaceId::new();
    let second_workspace = WorkspaceId::new();
    for (root, workspace) in [(&first, first_workspace), (&second, second_workspace)] {
        let state = workspace_state::resolve(&daemon, root).unwrap();
        usagi_core::infrastructure::store::lifecycle::DaemonLifecycleStore::new(state.dir())
            .initialize(
                &usagi_core::domain::session_lifecycle::WorkspaceLifecycleState::new(
                    workspace,
                    chrono::Utc::now(),
                ),
                root,
            )
            .unwrap();
    }
    let mut plan = daemon_restart_plan(first_workspace);
    plan.agents
        .extend(daemon_restart_plan(second_workspace).agents);
    let operation = OperationId("completed-workspace".to_owned());
    let mut pending =
        PendingDaemonAgentRestart::new(&operation, DaemonGeneration::new(), first.clone(), &plan);
    pending.agents[0].completed = true;
    write_pending_daemon_agent_restart(&data, &pending).unwrap();

    std::fs::remove_dir(&first).unwrap();
    let mut pending = read_pending_daemon_agent_restart(&data).unwrap().unwrap();
    assert_eq!(
        super::agent::pending_agent_workspace_roots(&data, &pending).unwrap(),
        [(second_workspace, second.clone())].into()
    );

    pending.agents[1].completed = true;
    assert!(super::agent::update_pending_daemon_agent_restart(&data, &mut pending).unwrap());
    std::fs::remove_dir(&second).unwrap();
    // Once every item completed, finalization needs no workspace state at all.
    std::fs::remove_dir_all(daemon.join(paths::WORKSPACE_STATE_DIR)).unwrap();
    std::fs::write(daemon.join(paths::WORKSPACE_STATE_DIR), "unavailable").unwrap();
    assert!(
        super::agent::pending_agent_workspace_roots(&data, &pending)
            .unwrap()
            .is_empty()
    );
    assert!(clear_pending_daemon_agent_restart(&data, &operation.0).unwrap());
    assert!(read_pending_daemon_agent_restart(&data).unwrap().is_none());
}

#[test]
fn bootstrap_lock_rejects_a_path_replacement_after_flock() {
    let directory = tempfile::tempdir_in("/tmp").unwrap();
    let data = directory.path().join("data");
    ensure_private_dir(&data).unwrap();
    let daemon = data.join("daemon");
    ensure_private_dir(&daemon).unwrap();
    let path = daemon.join("bootstrap.lock");
    let replacement = replace_private_lock_after_flock(&path);

    let error = acquire_bootstrap_lock(&data).unwrap_err();
    replacement.join().unwrap();
    assert!(error.to_string().contains("bootstrap lock"));
    let retry = acquire_bootstrap_lock(&data).unwrap();
    assert_private_lock_descriptor(&retry);
}

#[test]
fn record_and_instance_locks_reject_broad_modes_and_hardlinks_without_chmod() {
    use std::os::unix::fs::PermissionsExt;

    let directory = tempfile::tempdir_in("/tmp").unwrap();
    let daemon = directory.path().join("daemon");
    ensure_private_dir(&daemon).unwrap();

    let broad_record_lock = daemon.join("record.lock");
    std::fs::write(&broad_record_lock, []).unwrap();
    std::fs::set_permissions(&broad_record_lock, std::fs::Permissions::from_mode(0o644)).unwrap();
    let store = DaemonRecordStore::new(FsRecordFile {
        path: daemon.join("daemon.json"),
    });
    assert!(store.load().is_err());
    assert_eq!(
        std::fs::metadata(&broad_record_lock)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o644
    );
    std::fs::remove_file(&broad_record_lock).unwrap();

    let record_target = daemon.join("record-target");
    std::fs::write(&record_target, b"preserve").unwrap();
    std::fs::set_permissions(&record_target, std::fs::Permissions::from_mode(0o644)).unwrap();
    std::fs::hard_link(&record_target, daemon.join("record.lock")).unwrap();
    assert!(store.load().is_err());
    assert_eq!(std::fs::read(&record_target).unwrap(), b"preserve");
    assert_eq!(
        std::fs::metadata(&record_target)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o644
    );

    let broad_instance_lock = daemon.join("daemon.lock");
    std::fs::write(&broad_instance_lock, []).unwrap();
    std::fs::set_permissions(&broad_instance_lock, std::fs::Permissions::from_mode(0o640)).unwrap();
    let broad_instance = FileInstanceLock {
        path: broad_instance_lock.clone(),
        held: RefCell::new(None),
    };
    assert!(broad_instance.acquire().is_err());
    assert_eq!(
        std::fs::metadata(&broad_instance_lock)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o640
    );

    // Pre-identity daemon builds created their singleton lock through the
    // process umask. The exact owner/single-link 0644 residue is narrowed
    // through the validated descriptor; no other broad mode is accepted.
    std::fs::set_permissions(&broad_instance_lock, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert!(broad_instance.acquire().unwrap());
    assert_eq!(
        std::fs::metadata(&broad_instance_lock)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    drop(broad_instance);
    std::fs::remove_file(&broad_instance_lock).unwrap();

    let instance_target = daemon.join("instance-target");
    std::fs::write(&instance_target, b"preserve").unwrap();
    std::fs::set_permissions(&instance_target, std::fs::Permissions::from_mode(0o644)).unwrap();
    std::fs::hard_link(&instance_target, daemon.join("daemon.lock")).unwrap();
    let instance = FileInstanceLock {
        path: daemon.join("daemon.lock"),
        held: RefCell::new(None),
    };
    assert!(instance.acquire().is_err());
    assert_eq!(std::fs::read(&instance_target).unwrap(), b"preserve");
    assert_eq!(
        std::fs::metadata(instance_target)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o644
    );
}

#[test]
fn bootstrap_lock_rejects_symlink_hardlink_and_non_regular_nodes() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let directory = tempfile::tempdir_in("/tmp").unwrap();
    let data = directory.path().join("data");
    ensure_private_dir(&data).unwrap();
    let daemon = data.join("daemon");
    ensure_private_dir(&daemon).unwrap();
    let lock = daemon.join("bootstrap.lock");
    let target = daemon.join("target");
    std::fs::write(&target, b"preserve").unwrap();
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600)).unwrap();

    std::os::unix::fs::symlink(&target, &lock).unwrap();
    assert!(acquire_bootstrap_lock(&data).is_err());
    assert_eq!(std::fs::read(&target).unwrap(), b"preserve");
    std::fs::remove_file(&lock).unwrap();

    std::fs::hard_link(&target, &lock).unwrap();
    assert_eq!(std::fs::metadata(&target).unwrap().nlink(), 2);
    assert!(acquire_bootstrap_lock(&data).is_err());
    assert_eq!(std::fs::read(&target).unwrap(), b"preserve");
    assert_eq!(std::fs::metadata(&target).unwrap().mode() & 0o777, 0o600);
    std::fs::remove_file(&lock).unwrap();

    std::fs::create_dir(&lock).unwrap();
    assert!(acquire_bootstrap_lock(&data).is_err());
    std::fs::remove_dir(&lock).unwrap();

    // No broad mode other than the exact origin/main 0644 legacy state is
    // a valid umask residue or migration candidate.
    std::fs::write(&lock, []).unwrap();
    std::fs::set_permissions(&lock, std::fs::Permissions::from_mode(0o666)).unwrap();
    assert!(acquire_bootstrap_lock(&data).is_err());
    assert_eq!(std::fs::metadata(&lock).unwrap().mode() & 0o777, 0o666);

    // Use the sticky bit for the exact-mode boundary: Darwin strips set-id
    // bits when this test is built with coverage instrumentation.
    std::fs::set_permissions(&lock, std::fs::Permissions::from_mode(0o1600)).unwrap();
    assert_eq!(std::fs::metadata(&lock).unwrap().mode() & 0o7777, 0o1600);
    assert!(acquire_bootstrap_lock(&data).is_err());
    assert_eq!(std::fs::metadata(&lock).unwrap().mode() & 0o7777, 0o1600);

    // origin/main created bootstrap.lock without an explicit mode, so the
    // exact historical 0644 owner file is a one-time migration exception.
    std::fs::set_permissions(&lock, std::fs::Permissions::from_mode(0o644)).unwrap();
    let repaired = acquire_bootstrap_lock(&data).unwrap();
    assert_eq!(repaired.metadata().unwrap().mode() & 0o777, 0o600);
    drop(repaired);

    // A creator killed between create_new and fd-fchmod can leave the same
    // owner single-link inode at mode 000. Secure reopen repairs that
    // durable residue instead of permanently wedging every later client.
    std::fs::set_permissions(&lock, std::fs::Permissions::from_mode(0o000)).unwrap();
    let repaired = acquire_bootstrap_lock(&data).unwrap();
    assert_eq!(repaired.metadata().unwrap().mode() & 0o777, 0o600);
    assert_eq!(repaired.metadata().unwrap().nlink(), 1);
}

#[test]
fn ipc_ready_retains_listener_cleanup_ownership_until_retry_succeeds() {
    use std::os::unix::fs::PermissionsExt;

    let directory = tempfile::tempdir_in("/tmp").unwrap();
    let data = directory.path();
    let info = daemon_test_info();
    let listener = SecureUnixListener::bind(data, ipc_generation()).unwrap();
    let daemon = data.join("daemon");
    let socket = daemon.join(&listener.locator().endpoint);
    let cleanup = listener.cleanup_handle();
    let lock = daemon.join("current.lock");
    std::fs::set_permissions(&lock, std::fs::Permissions::from_mode(0o644)).unwrap();
    let ready = fresh_ipc_ready(data, &info);
    ready.publication_attempted.store(true, Ordering::Release);
    ready.published.store(true, Ordering::Release);
    *ready.listener.borrow_mut() = Some(listener);
    *ready.cleanup.borrow_mut() = Some(cleanup);

    assert!(ready.retire().is_err());
    assert!(ready.listener.borrow().is_some());
    assert!(ready.cleanup.borrow().is_some());
    assert!(socket.exists());
    assert!(daemon.join("current.json").exists());

    std::fs::set_permissions(&lock, std::fs::Permissions::from_mode(0o600)).unwrap();
    ready.retire().unwrap();
    assert!(ready.listener.borrow().is_none());
    assert!(ready.cleanup.borrow().is_none());
    assert!(!socket.exists());
    assert!(!daemon.join("current.json").exists());
}

#[test]
fn ipc_ready_retains_cleanup_token_when_accept_worker_panics() {
    use std::os::unix::fs::PermissionsExt;

    let directory = tempfile::tempdir_in("/tmp").unwrap();
    let data = directory.path();
    let info = daemon_test_info();
    let listener = SecureUnixListener::bind(data, ipc_generation()).unwrap();
    let daemon = data.join("daemon");
    let socket = daemon.join(&listener.locator().endpoint);
    let cleanup = listener.cleanup_handle();
    let lock = daemon.join("current.lock");
    std::fs::set_permissions(&lock, std::fs::Permissions::from_mode(0o644)).unwrap();
    let worker = std::thread::spawn(move || -> SecureUnixListener {
        let _listener = listener;
        panic!("injected accept-loop panic")
    });
    let ready = fresh_ipc_ready(data, &info);
    ready.publication_attempted.store(true, Ordering::Release);
    ready.published.store(true, Ordering::Release);
    *ready.worker.borrow_mut() = Some(worker);
    *ready.cleanup.borrow_mut() = Some(cleanup);

    assert!(ready.quiesce().is_err());
    assert!(ready.worker.borrow().is_none());
    assert!(ready.listener.borrow().is_none());
    assert!(ready.retire().is_err());
    assert!(ready.cleanup.borrow().is_some());
    assert!(socket.exists());
    assert!(daemon.join("current.json").exists());

    std::fs::set_permissions(&lock, std::fs::Permissions::from_mode(0o600)).unwrap();
    ready.retire().unwrap();
    assert!(ready.cleanup.borrow().is_none());
    assert!(!socket.exists());
    assert!(!daemon.join("current.json").exists());
}

#[test]
fn abnormal_startup_after_bind_keeps_retryable_cleanup_ownership() {
    use std::os::unix::fs::PermissionsExt;

    let directory = tempfile::tempdir_in("/tmp").unwrap();
    let data = directory.path();
    let info = daemon_test_info();
    let daemon = data.join("daemon");
    let socket = RefCell::new(None);
    let ready = fresh_ipc_ready(data, &info);

    let unsafe_locator_lock = |daemon: &Path| -> std::io::Result<()> {
        let lock = daemon.join("current.lock");
        if !lock.exists() {
            std::fs::write(&lock, b"")?;
        }
        std::fs::set_permissions(&lock, std::fs::Permissions::from_mode(0o644))
    };

    let error = ready
        .publish_with(|listener, _generation| {
            *socket.borrow_mut() = Some(daemon.join(&listener.locator().endpoint));
            // Break the locator lock so the listener's own `Drop` cannot
            // reclaim this endpoint: the retained cleanup token has to remain
            // the only retry path.
            unsafe_locator_lock(&daemon)?;
            Err(std::io::Error::other("injected post-bind startup failure"))
        })
        .unwrap_err();
    assert_eq!(error.to_string(), "injected post-bind startup failure");
    assert!(ready.cleanup.borrow().is_some());
    assert!(ready.publication_attempted.load(Ordering::Acquire));
    assert!(socket.borrow().as_ref().unwrap().exists());
    // Binding is not publishing: a startup that failed before the generation
    // authority ran leaves nothing for a client to discover.
    assert!(!daemon.join("current.json").exists());

    std::fs::set_permissions(
        daemon.join("current.lock"),
        std::fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    // Once published, an unreadable locator lock keeps retirement retryable
    // rather than letting the endpoint look cleanly reclaimed.
    ready.publish_current().unwrap();
    assert!(daemon.join("current.json").exists());
    unsafe_locator_lock(&daemon).unwrap();
    assert!(ready.retire().is_err());
    assert!(ready.cleanup.borrow().is_some());
    assert!(socket.borrow().as_ref().unwrap().exists());

    std::fs::set_permissions(
        daemon.join("current.lock"),
        std::fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    ready.retire().unwrap();
    assert!(ready.cleanup.borrow().is_none());
    assert!(!socket.borrow().as_ref().unwrap().exists());
    assert!(!daemon.join("current.json").exists());
}

/// A registry authority over a real data directory, bound to `ready`.
fn registry_authority<'a>(data_dir: &'a Path, ready: &'a IpcReady<'a>) -> RegistryAuthority<'a> {
    RegistryAuthority {
        data_dir,
        ready,
        build: current_build(),
        pid: std::process::id(),
        claimed: RefCell::new(None),
    }
}

/// The durable registry document, which must exist by the time this is read.
fn registry_document(
    data_dir: &Path,
) -> usagi_daemon::usecase::authority::registry::RegistryDocument {
    usagi_daemon::infrastructure::generation_registry::read_registry_document(data_dir)
        .unwrap()
        .expect("the daemon registered a generation")
}

#[test]
fn claiming_authority_registers_this_generation_and_then_publishes_current() {
    let directory = tempfile::tempdir_in("/tmp").unwrap();
    let data = directory.path();
    let info = daemon_test_info();
    let listener = SecureUnixListener::bind_private(data, ipc_generation()).unwrap();
    let generation = listener.locator().generation.clone();
    let ready = fresh_ipc_ready(data, &info);
    *ready.cleanup.borrow_mut() = Some(listener.cleanup_handle());
    let authority = registry_authority(data, &ready);

    // A bound endpoint is not yet discoverable.
    assert!(read_locator(&data.join("daemon")).is_err());

    authority.claim().unwrap();

    let document = registry_document(data);
    assert_eq!(
        document.current.map(|current| current.as_str()),
        Some(generation.0.clone())
    );
    let entry = document.generations.first().unwrap();
    assert_eq!(
        entry.role,
        usagi_daemon::usecase::generation::GenerationRole::Active
    );
    assert_eq!(entry.endpoint, listener.locator().endpoint);
    assert_eq!(entry.process.pid, std::process::id());
    // Only now is the endpoint discoverable, and by exactly the generation
    // the registry named.
    assert_eq!(
        read_locator(&data.join("daemon")).unwrap().generation,
        generation
    );

    // A repeated claim converges instead of consuming a second slot.
    authority.claim().unwrap();
    assert_eq!(registry_document(data).generations.len(), 1);

    authority.release().unwrap();
    assert_eq!(registry_document(data).current, None);
    // Releasing an authority that is already given up is not a failure.
    authority.release().unwrap();
}

#[test]
fn claiming_authority_before_binding_is_refused_without_touching_the_registry() {
    let directory = tempfile::tempdir_in("/tmp").unwrap();
    let data = directory.path();
    let info = daemon_test_info();
    let ready = fresh_ipc_ready(data, &info);
    let authority = registry_authority(data, &ready);

    assert_eq!(
        authority.claim().unwrap_err().kind(),
        std::io::ErrorKind::NotFound
    );
    assert_eq!(
        usagi_daemon::infrastructure::generation_registry::read_registry_document(data),
        Ok(None)
    );
    // Nothing was claimed, so there is nothing to release either.
    authority.release().unwrap();
}

#[test]
fn a_non_canonical_bound_generation_is_refused_before_the_registry_is_written() {
    let directory = tempfile::tempdir_in("/tmp").unwrap();
    let data = directory.path();
    let info = daemon_test_info();
    let listener = SecureUnixListener::bind_private(
        data,
        usagi_core::infrastructure::ipc::DaemonGeneration("not-a-generation".to_owned()),
    )
    .unwrap();
    let ready = fresh_ipc_ready(data, &info);
    *ready.cleanup.borrow_mut() = Some(listener.cleanup_handle());
    let authority = registry_authority(data, &ready);

    assert_eq!(
        authority.claim().unwrap_err().kind(),
        std::io::ErrorKind::InvalidData
    );
    assert_eq!(
        usagi_daemon::infrastructure::generation_registry::read_registry_document(data),
        Ok(None)
    );
}

#[test]
fn a_live_registered_authority_is_repaired_rather_than_displaced() {
    let directory = tempfile::tempdir_in("/tmp").unwrap();
    let data = directory.path();
    let info = daemon_test_info();
    let daemon = data.join("daemon");

    // A generation whose recorded process is this very test binary: the
    // recovery below can therefore prove it alive.
    let holder_listener = SecureUnixListener::bind_private(data, ipc_generation()).unwrap();
    let holder = holder_listener.locator().clone();
    let holder_ready = fresh_ipc_ready(data, &info);
    *holder_ready.cleanup.borrow_mut() = Some(holder_listener.cleanup_handle());
    registry_authority(data, &holder_ready).claim().unwrap();
    // Drop only the published locator, leaving the holder's endpoint bound and
    // the registry as the only surviving statement of authority.
    std::fs::remove_file(daemon.join("current.json")).unwrap();
    assert!(read_locator(&daemon).is_err());

    let listener = SecureUnixListener::bind_private(data, ipc_generation()).unwrap();
    let ready = fresh_ipc_ready(data, &info);
    *ready.cleanup.borrow_mut() = Some(listener.cleanup_handle());

    let error = registry_authority(data, &ready).claim().unwrap_err();

    assert!(
        error.to_string().contains("still holds registry authority"),
        "{error}"
    );
    // Recovery republished the live holder's own locator — the foreign-owner
    // publication path — and this process's endpoint was never published.
    assert_eq!(read_locator(&daemon).unwrap().generation, holder.generation);
    assert_eq!(registry_document(data).generations.len(), 1);
}

#[test]
fn a_generation_process_is_only_verified_by_its_exact_recorded_identity() {
    let pid = std::process::id();
    let live = own_process_identity(pid).unwrap();
    assert_eq!(
        observe_generation_process(&live),
        ProcessObservation::VerifiedAlive(live.clone())
    );

    // A recorded identity this observer could not have produced is not
    // comparable with the live process's, so it proves nothing.
    let incomparable = ProcessIdentity {
        start_identity: "another-incarnation".to_owned(),
        ..live.clone()
    };
    assert_eq!(
        observe_generation_process(&incomparable),
        ProcessObservation::Unknown
    );

    // The same scheme with another start: the PID was handed to a later
    // process, so the recorded one is proved gone.
    let mut fields = live.start_identity.split(':');
    let scheme = fields.next().unwrap();
    let reused = ProcessIdentity {
        start_identity: fields.fold(scheme.to_owned(), |identity, _| identity + ":0"),
        ..live.clone()
    };
    assert_ne!(reused.start_identity, live.start_identity);
    assert_eq!(
        observe_generation_process(&reused),
        ProcessObservation::Gone
    );

    let legacy = ProcessIdentity {
        start_identity: String::new(),
        ..live
    };
    assert_eq!(
        observe_generation_process(&legacy),
        ProcessObservation::Unknown
    );

    // A PID far above the OS maximum names no process at all.
    let absent = ProcessIdentity {
        pid: 2_000_000_000,
        ..live
    };
    assert_eq!(
        observe_generation_process(&absent),
        ProcessObservation::Gone
    );
}

#[test]
fn forced_transition_stops_a_live_draining_generation_before_stale_cleanup() {
    use usagi_daemon::usecase::authority::registry::{GenerationEntry, RegistryFile};

    let directory = tempfile::tempdir_in("/tmp").unwrap();
    let data = directory.path();
    let mut draining = Command::new("sleep").arg("30").spawn().unwrap();
    let draining_process = ProcessIdentity {
        pid: draining.id(),
        start_identity: process_start_identity(draining.id()).unwrap(),
        process_group: process_group(draining.id()).unwrap(),
    };
    let mut retired = Command::new("sleep").arg("30").spawn().unwrap();
    let retired_process = ProcessIdentity {
        pid: retired.id(),
        start_identity: process_start_identity(retired.id()).unwrap(),
        process_group: process_group(retired.id()).unwrap(),
    };
    let entry = |role, process: ProcessIdentity| GenerationEntry {
        generation: DaemonGeneration::new(),
        role,
        endpoint: format!("generations/{}/daemon.sock", process.pid),
        process,
        expected_build: current_build(),
        verified_build: Some(current_build()),
        revision: 1,
    };
    let document = RegistryDocument {
        revision: 1,
        generations: vec![
            entry(GenerationRole::Draining, draining_process),
            entry(GenerationRole::Retired, retired_process),
        ],
        ..RegistryDocument::default()
    };
    assert!(
        GenerationRegistryFile::new(data)
            .unwrap()
            .compare_and_write(None, &serde_json::to_string(&document).unwrap())
            .unwrap()
    );
    let control = RegistryGenerationControl::production(data.to_path_buf());
    assert!(control.has_live().unwrap());

    // Reap concurrently: an unreaped fixture child remains visible as a
    // zombie, while a real daemon generation is reaped by its process owner.
    let draining_waiter = std::thread::spawn(move || draining.wait().unwrap());
    control.shutdown_all().unwrap();
    assert!(!draining_waiter.join().unwrap().success());
    assert!(!control.has_live().unwrap());
    assert!(
        retired.try_wait().unwrap().is_none(),
        "retired generations must never be signalled"
    );
    retired.kill().unwrap();
    retired.wait().unwrap();
}

/// `--force` is the operator's escape hatch, so it has to end with the
/// generation actually gone. A daemon draining Agent runtimes and PTYs can
/// outlast any fixed SIGTERM window, and one that never exits outlasts every
/// window — so the transition escalates rather than reporting a timeout
/// while leaving the process running and every later command refusing on it.
#[test]
fn a_forced_transition_escalates_to_sigkill_when_sigterm_is_ignored() {
    use std::os::unix::fs::PermissionsExt as _;
    use std::os::unix::process::ExitStatusExt as _;
    use usagi_daemon::usecase::authority::registry::{GenerationEntry, RegistryFile};

    let directory = tempfile::tempdir_in("/tmp").unwrap();
    let data = directory.path();
    let program = data.join("deaf-to-sigterm");
    // The marker is written *after* the trap is installed, so the test can
    // wait for the child to actually be deaf before signalling it. Spawning
    // and signalling straight away races the shell's own startup, and the
    // run where SIGTERM lands first would read as "escalation not needed".
    std::fs::write(
        &program,
        "#!/bin/sh\ntrap '' TERM\n: > \"$1\"\nwhile :; do sleep 1; done\n",
    )
    .unwrap();
    std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).unwrap();
    let deaf_marker = data.join("deaf.ready");
    let mut deaf = Command::new(&program).arg(&deaf_marker).spawn().unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    while !deaf_marker.exists() {
        assert!(
            Instant::now() < deadline,
            "the fixture child never installed its SIGTERM trap"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let process = ProcessIdentity {
        pid: deaf.id(),
        start_identity: process_start_identity(deaf.id()).unwrap(),
        process_group: process_group(deaf.id()).unwrap(),
    };
    let document = RegistryDocument {
        revision: 1,
        generations: vec![GenerationEntry {
            generation: DaemonGeneration::new(),
            role: GenerationRole::Active,
            endpoint: format!("generations/{}/daemon.sock", process.pid),
            process,
            expected_build: current_build(),
            verified_build: Some(current_build()),
            revision: 1,
        }],
        ..RegistryDocument::default()
    };
    assert!(
        GenerationRegistryFile::new(data)
            .unwrap()
            .compare_and_write(None, &serde_json::to_string(&document).unwrap())
            .unwrap()
    );
    let control = RegistryGenerationControl {
        data_dir: data.to_path_buf(),
        // The escalation is what is under test, not the length of the
        // production grace, so this waits only long enough to prove SIGTERM
        // was given its turn first.
        term_grace: Duration::from_millis(300),
        kill_grace: Duration::from_secs(5),
    };
    assert!(control.has_live().unwrap());

    // Reap concurrently: a killed fixture child stays visible as a zombie
    // until someone waits on it, and the exact-identity probe would keep
    // reading that zombie as live.
    let waiter = std::thread::spawn(move || deaf.wait().unwrap());
    control.shutdown_all().unwrap();
    let status = waiter.join().unwrap();
    assert!(!status.success());
    assert_eq!(
        status.signal(),
        Some(libc::SIGKILL),
        "a generation that ignores SIGTERM has to be escalated, not reported as a timeout"
    );
    assert!(!control.has_live().unwrap());
}

#[test]
fn publishing_current_before_binding_is_refused() {
    let directory = tempfile::tempdir_in("/tmp").unwrap();
    let info = daemon_test_info();
    let ready = fresh_ipc_ready(directory.path(), &info);

    assert_eq!(
        ready.publish_current().unwrap_err().kind(),
        std::io::ErrorKind::NotFound
    );
    assert!(ready.bound_endpoint().is_none());
}

#[test]
fn stale_cleanup_keeps_record_until_endpoint_retry_proves_absence() {
    use std::mem::ManuallyDrop;
    use std::os::unix::fs::PermissionsExt;

    let directory = tempfile::tempdir_in("/tmp").unwrap();
    let data = directory.path();
    let info = daemon_test_info();
    let daemon = data.join("daemon");
    let mut listener = ManuallyDrop::new(SecureUnixListener::bind(data, ipc_generation()).unwrap());
    let socket = daemon.join(&listener.locator().endpoint);
    let record_path = daemon.join("daemon.json");
    let store = DaemonRecordStore::new(FsRecordFile { path: record_path });
    let record = usagi_core::domain::daemon::DaemonRecord::new(4242);
    store.save(&record).unwrap();
    let ready = fresh_ipc_ready(data, &info);
    let lock = daemon.join("current.lock");
    std::fs::set_permissions(&lock, std::fs::Permissions::from_mode(0o644)).unwrap();

    assert!(ready.cleanup_if(&store, &record).is_err());
    assert_eq!(store.load().unwrap(), Some(record.clone()));
    assert!(socket.exists());
    assert!(daemon.join("current.json").exists());

    std::fs::set_permissions(&lock, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(
        ready.cleanup_if(&store, &record).unwrap(),
        StaleCleanup::Cleared
    );
    assert_eq!(store.load().unwrap(), None);
    assert!(!socket.exists());
    assert!(!daemon.join("current.json").exists());
    // SAFETY: the listener was not moved or dropped; cleanup is idempotent.
    unsafe { ManuallyDrop::drop(&mut listener) };
}

#[test]
fn unavailable_client_errors_preserve_the_safe_reason() {
    let expected = PathBuf::from("available");
    assert_eq!(client_result(Ok(expected.clone())), Ok(expected));
    assert!(matches!(
        client_result::<PathBuf>(Err(anyhow::anyhow!("data directory unavailable"))),
        Err(ClientError::Unavailable(message)) if message == "data directory unavailable"
    ));
}

#[test]
fn the_declared_workspace_prefers_the_opened_one_then_the_injected_root() {
    let directory = tempfile::tempdir_in("/tmp").unwrap();
    let workspace = directory.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();
    let canonical_root =
        paths::wire_workspace_root(paths::canonical_workspace_root(&workspace).unwrap());
    let canonical = ClientWorkspace::Bound {
        root: canonical_root,
    };

    // A daemon-provisioned child declares the trusted root the daemon
    // injected, not whatever directory the provider left it in.
    assert_eq!(
        declared_client_workspace(
            None,
            Some(workspace.clone().into_os_string()),
            Ok(directory.path().join("elsewhere")),
        ),
        canonical
    );

    // Every other surface declares its canonical working directory, so a
    // subdirectory spelling still resolves onto the one comparable root. An
    // empty injection is ignored rather than treated as a root.
    assert_eq!(
        declared_client_workspace(
            None,
            Some(std::ffi::OsString::new()),
            Ok(workspace.join(".").join("..").join("workspace")),
        ),
        canonical
    );

    // An unresolvable directory is declared exactly as spelled: the daemon
    // refuses it rather than this client assuming that it matches.
    let missing = workspace.join("absent");
    assert_eq!(
        declared_client_workspace(None, None, Ok(missing.clone())),
        ClientWorkspace::Bound {
            root: paths::wire_workspace_root(&missing),
        }
    );

    // With no working directory at all there is nothing to declare, and an
    // empty root is refused by every daemon.
    assert_eq!(
        declared_client_workspace(
            None,
            None,
            Err(std::io::Error::other("no working directory"))
        ),
        ClientWorkspace::Bound {
            root: String::new(),
        }
    );

    // An opened workspace outranks both: it is the workspace whose sessions
    // the surface is about to show, so the daemon must serve exactly it. The
    // injected root and the working directory would both be admitted here
    // (they are the trusted root and a directory below it), which is how the
    // title and the session list used to disagree.
    let opened = directory.path().join("other");
    std::fs::create_dir(&opened).unwrap();
    let opened_canonical = paths::canonical_workspace_root(&opened).unwrap();
    assert_eq!(
        declared_client_workspace(
            Some(opened_canonical.clone()),
            Some(workspace.clone().into_os_string()),
            Ok(workspace.join("crates")),
        ),
        ClientWorkspace::Selected {
            root: paths::wire_workspace_root(&opened_canonical),
        }
    );
}

#[test]
fn declaring_the_opened_workspace_selects_it_for_every_later_connection() {
    let directory = tempfile::tempdir_in("/tmp").unwrap();
    let workspace = directory.path().join("workspace");
    std::fs::create_dir(&workspace).unwrap();

    let canonical = declare_opened_workspace(&workspace).unwrap();
    assert_eq!(
        canonical,
        paths::canonical_workspace_root(&workspace).unwrap()
    );
    assert_eq!(opened_workspace().as_deref(), Some(canonical.as_path()));
    assert_eq!(
        client_workspace(),
        ClientWorkspace::Selected {
            root: paths::wire_workspace_root(&canonical),
        }
    );

    // `usagi hop` opens several workspaces in one process, so the latest
    // selection replaces the previous one.
    let second = directory.path().join("second");
    std::fs::create_dir(&second).unwrap();
    let second_canonical = declare_opened_workspace(&second).unwrap();
    assert_eq!(
        client_workspace(),
        ClientWorkspace::Selected {
            root: paths::wire_workspace_root(&second_canonical),
        }
    );

    // A path that cannot be resolved is reported instead of being declared,
    // and it leaves the previous selection untouched.
    assert!(declare_opened_workspace(&directory.path().join("absent")).is_err());
    assert_eq!(
        opened_workspace().as_deref(),
        Some(second_canonical.as_path())
    );

    // A root with no wire spelling is reported before anything connects or
    // starts a daemon: no daemon can own it, because its own authority record
    // and the workspace registry are JSON.
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;

        let name = std::ffi::OsString::from_vec(b"workspace-\xff".to_vec());
        let unnameable = directory.path().join(name);
        if std::fs::create_dir(&unnameable).is_ok() {
            let error = declare_opened_workspace(&unnameable).unwrap_err();
            assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
            assert!(error.to_string().contains("not valid UTF-8"), "{error}");
            assert_eq!(
                opened_workspace().as_deref(),
                Some(second_canonical.as_path())
            );
        }
    }

    *OPENED_WORKSPACE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
}

#[test]
fn a_lifecycle_start_runs_in_the_workspace_being_opened() {
    use std::ffi::OsStr;

    let exe = PathBuf::from("/usr/bin/usagi");
    let home = OsStr::new("usagi tools/local");
    let start = lifecycle_command(&exe, &["daemon", "start"], None, Some(home)).unwrap();
    // Without a selection the child inherits this process's directory, which
    // is what a plain `usagi daemon start` means.
    assert_eq!(start.get_current_dir(), None);
    assert!(start.get_envs().next().is_none());
    assert_eq!(
        start.get_args().collect::<Vec<_>>(),
        vec!["daemon", "start"]
    );

    // A daemon takes authority over the workspace of its start-up directory,
    // so a client opening a workspace must start it there — otherwise the
    // fresh daemon would bind this process's directory and then refuse the
    // very connection that started it.
    let opened = PathBuf::from("/workspace/root");
    let restart =
        lifecycle_command(&exe, &["daemon", "restart"], Some(&opened), Some(home)).unwrap();
    assert_eq!(restart.get_current_dir(), Some(opened.as_path()));
    let base = std::env::current_dir().unwrap().join(home);
    assert_eq!(
        restart.get_envs().collect::<Vec<_>>(),
        [(OsStr::new(paths::DATA_DIR_ENV), Some(base.as_os_str()))]
    );
    // Development consumes a build-mismatch trigger with a *planned*
    // replacement: the live-runtime guard decides between a cold transition
    // and a seamless rollover, so no `--force` override is passed and a
    // rebuild cannot kill another client's Agent.
    assert_eq!(
        restart.get_args().collect::<Vec<_>>(),
        vec!["daemon", "restart"]
    );
}

#[test]
fn a_lifecycle_failure_preserves_the_childs_diagnostic() {
    assert_eq!(
        lifecycle_failure_message(
            "start",
            b"error: workspace fence is already held\n",
            b"ignored fallback\n",
        ),
        "daemon start failed: error: workspace fence is already held"
    );
    assert_eq!(
        lifecycle_failure_message("restart", b"", b""),
        "daemon restart failed"
    );
    assert_eq!(
        lifecycle_failure_message("start", b"", b"refused on stdout\n"),
        "daemon start failed: refused on stdout"
    );
}

#[test]
fn a_reused_build_mismatch_is_recorded_once_per_daemon_artifact() {
    let running = test_build("a");
    let expected = test_build("b");
    let trigger = build_rollover_trigger(&running, &expected, "development", false).unwrap();

    let entry = reused_build_mismatch_record(&trigger, "live runtime preserved")
        .expect("the first observation of a mismatch is recorded");
    assert!(entry.contains(&running.artifact), "{entry}");
    assert!(entry.contains(&expected.artifact), "{entry}");
    assert!(entry.contains("live runtime preserved"), "{entry}");
    // Every bootstrapped lane observes the same standing mismatch, so the
    // trail stays one entry instead of one per connection.
    assert_eq!(
        reused_build_mismatch_record(&trigger, "live runtime preserved"),
        None
    );
}

#[test]
fn only_development_attempts_automatic_build_replacement() {
    assert!(should_attempt_automatic_replacement(
        paths::RuntimeMode::Development
    ));
    assert!(!should_attempt_automatic_replacement(
        paths::RuntimeMode::Production
    ));
    assert!(!should_attempt_automatic_replacement(
        paths::RuntimeMode::Local
    ));
}

/// A known artifact identity whose source digest is distinguished by `seed`.
fn test_build(seed: &str) -> BuildIdentity {
    usagi_core::infrastructure::ipc::build_identity(
        "2.0.0",
        "test",
        "test-target",
        "debug",
        &seed.repeat(64),
    )
}

#[test]
fn client_bootstrap_recovery_uses_the_instance_fence_not_a_raw_pid() {
    use std::mem::ManuallyDrop;

    let directory = tempfile::tempdir_in("/tmp").unwrap();
    let data = directory.path();
    let daemon = data.join("daemon");
    let mut listener = ManuallyDrop::new(SecureUnixListener::bind(data, ipc_generation()).unwrap());
    let socket = daemon.join(&listener.locator().endpoint);
    let store = DaemonRecordStore::new(FsRecordFile {
        path: daemon.join("daemon.json"),
    });
    // The PID is deliberately live (this test process), modelling PID
    // reuse. Acquiring daemon.lock proves that this live process is not the
    // daemon owner, and recovery never sends it a signal.
    let record = DaemonRecord::identified(std::process::id(), "reused-process");
    store.save(&record).unwrap();

    assert_eq!(
        recover_stale_client_endpoint(data).unwrap(),
        bootstrap::StaleRecovery::Recovered
    );
    assert_eq!(store.load().unwrap(), None);
    assert!(!socket.exists());
    assert!(!daemon.join("current.json").exists());
    assert!(
        ExactProcessControl
            .process_start_identity(std::process::id())
            .is_ok()
    );

    // SAFETY: recovery removed only filesystem artifacts; dropping closes
    // the still-owned listener fd and its cleanup is idempotent.
    unsafe { ManuallyDrop::drop(&mut listener) };
}

#[test]
fn client_bootstrap_recovers_a_socket_first_partial_retire_with_a_reused_live_pid() {
    use std::mem::ManuallyDrop;

    let directory = tempfile::tempdir_in("/tmp").unwrap();
    let data = directory.path();
    let daemon = data.join("daemon");
    let mut listener = ManuallyDrop::new(SecureUnixListener::bind(data, ipc_generation()).unwrap());
    let cleanup = listener.cleanup_handle();
    let socket = daemon.join(&listener.locator().endpoint);
    let current = daemon.join("current.json");
    let alias = daemon.join("current.alias");
    let store = DaemonRecordStore::new(FsRecordFile {
        path: daemon.join("daemon.json"),
    });
    // Model PID reuse: this process is alive, but it does not own the
    // daemon singleton. Recovery must use daemon.lock rather than the PID.
    let record = DaemonRecord::identified(std::process::id(), "reused-process");
    store.save(&record).unwrap();

    // A locator hardlink forces retirement to stop after its socket-first
    // step. Once the unsafe alias is repaired, the durable state is the
    // exact crash window: record + locator remain, while the socket is
    // absent. That endpoint absence must enter fenced recovery instead of
    // the raw `NotFound => start` path.
    std::fs::hard_link(&current, &alias).unwrap();
    assert_eq!(
        cleanup.retire().unwrap_err().kind(),
        std::io::ErrorKind::PermissionDenied
    );
    assert!(!socket.exists());
    assert!(current.exists());
    assert_eq!(store.load().unwrap(), Some(record));
    std::fs::remove_file(alias).unwrap();
    assert_eq!(
        usagi_daemon::infrastructure::unix_transport::connect_current(data)
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::ConnectionRefused
    );

    assert_eq!(
        recover_stale_client_endpoint(data).unwrap(),
        bootstrap::StaleRecovery::Recovered
    );
    assert_eq!(store.load().unwrap(), None);
    assert!(!current.exists());
    assert!(
        ExactProcessControl
            .process_start_identity(std::process::id())
            .is_ok()
    );

    // SAFETY: recovery removed only filesystem artifacts; dropping closes
    // the still-owned listener fd and its cleanup is idempotent.
    unsafe { ManuallyDrop::drop(&mut listener) };
}

#[test]
fn client_bootstrap_reclaims_an_unverified_owner_without_signalling() {
    use std::mem::ManuallyDrop;

    let directory = tempfile::tempdir_in("/tmp").unwrap();
    let data = directory.path();
    let daemon = data.join("daemon");
    let mut listener = ManuallyDrop::new(SecureUnixListener::bind(data, ipc_generation()).unwrap());
    let socket = daemon.join(&listener.locator().endpoint);
    let store = DaemonRecordStore::new(FsRecordFile {
        path: daemon.join("daemon.json"),
    });
    // A legacy record carries no signal identity. The live PID therefore
    // remains unverified, but daemon.lock proves this process does not own
    // the active role. Recovery reclaims the endpoint without ever
    // addressing that PID.
    let record = DaemonRecord::new(std::process::id());
    store.save(&record).unwrap();
    assert_eq!(
        ExactProcessControl.observe(&record),
        DaemonProcessObservation::Unknown
    );

    assert_eq!(
        recover_stale_client_endpoint(data).unwrap(),
        bootstrap::StaleRecovery::Recovered
    );
    assert_eq!(store.load().unwrap(), None);
    assert!(!socket.exists());
    assert!(!daemon.join("current.json").exists());
    assert!(
        ExactProcessControl
            .process_start_identity(std::process::id())
            .is_ok(),
        "recovery must not signal the unverified PID"
    );

    // SAFETY: the listener has not moved and still owns normal cleanup.
    unsafe { ManuallyDrop::drop(&mut listener) };
}

/// The instance lock this recovery holds excludes another *active* daemon,
/// not a standby — which holds no lock, so its live socket looks exactly like
/// a crashed generation's leftover on the filesystem. Sweeping it would leave
/// the registry naming a verified successor that nobody accepts on, which is
/// the same hazard the daemon-side sweep already guards against.
#[test]
fn client_bootstrap_recovery_preserves_a_live_standby_endpoint() {
    use std::mem::ManuallyDrop;
    use std::os::unix::fs::PermissionsExt;
    use usagi_daemon::usecase::authority::registry::{
        GenerationEntry, REGISTRY_SCHEMA, RegistryDocument,
    };
    use usagi_daemon::usecase::generation::GenerationRole;

    let directory = tempfile::tempdir_in("/tmp").unwrap();
    let data = directory.path();
    let daemon = data.join("daemon");

    // The dead active's published endpoint, and a live standby's private one.
    let mut dead = ManuallyDrop::new(SecureUnixListener::bind(data, ipc_generation()).unwrap());
    let dead_socket = daemon.join(&dead.locator().endpoint);
    let standby = SecureUnixListener::bind_private(data, ipc_generation()).unwrap();
    let standby_socket = daemon.join(&standby.locator().endpoint);
    assert!(dead_socket.exists() && standby_socket.exists());

    let active_generation =
        usagi_core::domain::id::DaemonGeneration::parse(&dead.locator().generation.0).unwrap();
    let standby_generation =
        usagi_core::domain::id::DaemonGeneration::parse(&standby.locator().generation.0).unwrap();
    // The standby's recorded process is this one, which the OS proves alive;
    // the active's is a PID that has been reused, which it cannot.
    let live = own_process_identity(std::process::id()).unwrap();
    let mut gone = live.clone();
    gone.start_identity = "gone".to_owned();
    let entry = |generation, role, endpoint: &str, process: ProcessIdentity| GenerationEntry {
        generation,
        role,
        endpoint: endpoint.to_owned(),
        process,
        expected_build: current_build(),
        verified_build: Some(current_build()),
        revision: 1,
    };
    let document = RegistryDocument {
        schema: REGISTRY_SCHEMA.to_owned(),
        revision: 1,
        current: Some(active_generation),
        generations: vec![
            entry(
                active_generation,
                GenerationRole::Active,
                &dead.locator().endpoint,
                gone,
            ),
            entry(
                standby_generation,
                GenerationRole::Standby,
                &standby.locator().endpoint,
                live,
            ),
        ],
        handoff: None,
        completed_operation: None,
    };
    // Written the way the daemon writes it: the private read this recovery
    // performs rejects a world-readable document.
    let registry = daemon.join("generations.json");
    std::fs::write(&registry, serde_json::to_string(&document).unwrap()).unwrap();
    std::fs::set_permissions(&registry, std::fs::Permissions::from_mode(0o600)).unwrap();

    // A record whose identity no longer matches its PID is proved stale, which
    // is what admits this recovery at all.
    let store = DaemonRecordStore::new(FsRecordFile {
        path: daemon.join("daemon.json"),
    });
    store
        .save(&DaemonRecord::identified(std::process::id(), "gone"))
        .unwrap();

    assert_eq!(
        recover_stale_client_endpoint(data).unwrap(),
        bootstrap::StaleRecovery::Recovered
    );

    // The crashed generation's residue is reclaimed, and the live standby's
    // socket — which its own process is still accepting on — is not.
    assert!(!dead_socket.exists());
    assert!(
        standby_socket.exists(),
        "client recovery swept a live standby endpoint"
    );
    assert_eq!(store.load().unwrap(), None);

    drop(standby);
    // SAFETY: recovery removed only filesystem artifacts; dropping closes the
    // still-owned listener fd and its cleanup is idempotent.
    unsafe { ManuallyDrop::drop(&mut dead) };
}

#[test]
fn client_bootstrap_recovery_requires_an_exact_lifecycle_record() {
    use std::mem::ManuallyDrop;

    let directory = tempfile::tempdir_in("/tmp").unwrap();
    let data = directory.path();
    let daemon = data.join("daemon");
    let mut listener = ManuallyDrop::new(SecureUnixListener::bind(data, ipc_generation()).unwrap());
    let socket = daemon.join(&listener.locator().endpoint);

    assert_eq!(
        recover_stale_client_endpoint(data).unwrap(),
        bootstrap::StaleRecovery::NotProven
    );
    assert!(socket.exists());
    assert!(daemon.join("current.json").exists());

    // SAFETY: the listener has not moved and still owns normal cleanup.
    unsafe { ManuallyDrop::drop(&mut listener) };
}

#[test]
fn client_bootstrap_recovery_preserves_an_active_owner() {
    use std::mem::ManuallyDrop;

    let directory = tempfile::tempdir_in("/tmp").unwrap();
    let data = directory.path();
    let daemon = data.join("daemon");
    let mut listener = ManuallyDrop::new(SecureUnixListener::bind(data, ipc_generation()).unwrap());
    let locator = listener.locator().clone();
    let socket = daemon.join(&locator.endpoint);
    let store = DaemonRecordStore::new(FsRecordFile {
        path: daemon.join("daemon.json"),
    });
    let record = DaemonRecord::identified(4242, "gone-process");
    store.save(&record).unwrap();

    assert_eq!(
        recover_stale_client_endpoint_with(
            data,
            |_lock| Ok(false),
            || panic!("post-lock effects must not run for an active owner"),
        )
        .unwrap(),
        bootstrap::StaleRecovery::OwnerActive
    );
    assert_eq!(store.load().unwrap(), Some(record));
    assert_eq!(
        usagi_daemon::infrastructure::unix_transport::read_locator(&daemon).unwrap(),
        locator
    );
    assert!(socket.exists());

    // SAFETY: the listener has not moved and still owns normal cleanup.
    unsafe { ManuallyDrop::drop(&mut listener) };
}

#[test]
fn client_bootstrap_recovery_preserves_a_record_replaced_after_instance_lock() {
    use std::mem::ManuallyDrop;

    let directory = tempfile::tempdir_in("/tmp").unwrap();
    let data = directory.path();
    let daemon = data.join("daemon");
    let mut listener = ManuallyDrop::new(SecureUnixListener::bind(data, ipc_generation()).unwrap());
    let locator = listener.locator().clone();
    let socket = daemon.join(&locator.endpoint);
    let store = DaemonRecordStore::new(FsRecordFile {
        path: daemon.join("daemon.json"),
    });
    let old = usagi_core::domain::daemon::DaemonRecord::new(4242);
    let replacement = usagi_core::domain::daemon::DaemonRecord {
        pid: old.pid,
        process_start_identity: old.process_start_identity.clone(),
        started_at: old.started_at + chrono::Duration::nanoseconds(1),
    };
    store.save(&old).unwrap();

    assert_eq!(
        recover_stale_client_endpoint_with(data, InstanceLock::acquire, || {
            store.save(&replacement).unwrap();
        })
        .unwrap(),
        bootstrap::StaleRecovery::NotProven
    );
    assert_eq!(store.load().unwrap(), Some(replacement));
    assert_eq!(
        usagi_daemon::infrastructure::unix_transport::read_locator(&daemon).unwrap(),
        locator
    );
    assert!(socket.exists());

    // SAFETY: the listener has not moved and still owns normal cleanup.
    unsafe { ManuallyDrop::drop(&mut listener) };
}

#[test]
fn client_bootstrap_recovery_keeps_record_when_current_lock_is_unsafe() {
    use std::mem::ManuallyDrop;
    use std::os::unix::fs::PermissionsExt;

    let directory = tempfile::tempdir_in("/tmp").unwrap();
    let data = directory.path();
    let daemon = data.join("daemon");
    let mut listener = ManuallyDrop::new(SecureUnixListener::bind(data, ipc_generation()).unwrap());
    let store = DaemonRecordStore::new(FsRecordFile {
        path: daemon.join("daemon.json"),
    });
    let record = DaemonRecord::identified(4242, "gone-process");
    store.save(&record).unwrap();
    let current_lock = daemon.join("current.lock");
    std::fs::set_permissions(&current_lock, std::fs::Permissions::from_mode(0o644)).unwrap();

    assert!(recover_stale_client_endpoint(data).is_err());
    assert_eq!(store.load().unwrap(), Some(record));
    assert!(daemon.join("current.json").exists());

    std::fs::set_permissions(&current_lock, std::fs::Permissions::from_mode(0o600)).unwrap();
    // SAFETY: the listener has not moved and still owns normal cleanup.
    unsafe { ManuallyDrop::drop(&mut listener) };
}

#[test]
fn stale_retry_clears_record_only_after_socket_first_partial_retire_commits_locator() {
    use std::mem::ManuallyDrop;

    let directory = tempfile::tempdir_in("/tmp").unwrap();
    let data = directory.path();
    let info = daemon_test_info();
    let daemon = data.join("daemon");
    let mut listener = ManuallyDrop::new(SecureUnixListener::bind(data, ipc_generation()).unwrap());
    let cleanup = listener.cleanup_handle();
    let socket = daemon.join(&listener.locator().endpoint);
    let current = daemon.join("current.json");
    let alias = daemon.join("current.alias");
    std::fs::hard_link(&current, &alias).unwrap();
    let store = DaemonRecordStore::new(FsRecordFile {
        path: daemon.join("daemon.json"),
    });
    let record = usagi_core::domain::daemon::DaemonRecord::new(4242);
    store.save(&record).unwrap();

    assert_eq!(
        cleanup.retire().unwrap_err().kind(),
        std::io::ErrorKind::PermissionDenied
    );
    assert!(!socket.exists(), "owned socket is the first cleanup step");
    assert!(current.exists(), "unsafe locator remains the commit fence");
    assert_eq!(store.load().unwrap(), Some(record.clone()));

    std::fs::remove_file(alias).unwrap();
    let ready = fresh_ipc_ready(data, &info);
    assert_eq!(
        ready.cleanup_if(&store, &record).unwrap(),
        StaleCleanup::Cleared
    );
    assert_eq!(store.load().unwrap(), None);
    assert!(!current.exists());
    // SAFETY: the listener was not moved or dropped; cleanup is idempotent.
    unsafe { ManuallyDrop::drop(&mut listener) };
}

#[test]
fn serve_preserves_stale_record_until_real_pre_registration_recovery_succeeds() {
    use std::mem::ManuallyDrop;
    use std::os::unix::fs::PermissionsExt;

    let directory = tempfile::tempdir_in("/tmp").unwrap();
    let data = directory.path();
    let info = daemon_test_info();
    let daemon = data.join("daemon");
    let mut listener = ManuallyDrop::new(SecureUnixListener::bind(data, ipc_generation()).unwrap());
    let socket = daemon.join(&listener.locator().endpoint);
    let current = daemon.join("current.json");
    let current_lock = daemon.join("current.lock");
    let store = DaemonRecordStore::new(FsRecordFile {
        path: daemon.join("daemon.json"),
    });
    let stale = usagi_core::domain::daemon::DaemonRecord::new(4242);
    store.save(&stale).unwrap();
    std::fs::set_permissions(&current_lock, std::fs::Permissions::from_mode(0o644)).unwrap();
    let publishes = Cell::new(0);

    {
        let ready = fresh_ipc_ready(data, &info);
        let recovery = RecoveryOnlyReady {
            ready: &ready,
            publishes: &publishes,
        };
        let lock = FileInstanceLock {
            path: daemon.join("daemon.lock"),
            held: RefCell::new(None),
        };
        assert!(
            usagi_daemon::usecase::serve::serve(
                &mut Vec::new(),
                &store,
                &recovery,
                &NoGenerationAuthority,
                &ImmediateTestShutdown,
                &AcquiredWorkspaceFence,
                &lock,
                &FixedIdentitySource("test:7777"),
                7777,
                &info,
            )
            .is_err()
        );
    }
    assert_eq!(store.load().unwrap(), Some(stale));
    assert_eq!(publishes.get(), 0);
    assert!(socket.exists());
    assert!(current.exists());

    std::fs::set_permissions(&current_lock, std::fs::Permissions::from_mode(0o600)).unwrap();
    {
        let ready = fresh_ipc_ready(data, &info);
        let recovery = RecoveryOnlyReady {
            ready: &ready,
            publishes: &publishes,
        };
        let lock = FileInstanceLock {
            path: daemon.join("daemon.lock"),
            held: RefCell::new(None),
        };
        usagi_daemon::usecase::serve::serve(
            &mut Vec::new(),
            &store,
            &recovery,
            &NoGenerationAuthority,
            &ImmediateTestShutdown,
            &AcquiredWorkspaceFence,
            &lock,
            &FixedIdentitySource("test:7777"),
            7777,
            &info,
        )
        .unwrap();
    }
    assert_eq!(publishes.get(), 1);
    assert_eq!(store.load().unwrap(), None);
    assert!(!socket.exists());
    assert!(!current.exists());
    // SAFETY: the listener was not moved or dropped; stale recovery already
    // removed its filesystem endpoint and Drop only closes the descriptor.
    unsafe { ManuallyDrop::drop(&mut listener) };
}

#[test]
fn stale_cleanup_preserves_a_saved_replacement_generation() {
    let directory = tempfile::tempdir_in("/tmp").unwrap();
    let data = directory.path();
    let info = daemon_test_info();
    let daemon = data.join("daemon");
    let old_listener = SecureUnixListener::bind(data, ipc_generation()).unwrap();
    let replacement_listener = SecureUnixListener::bind(data, ipc_generation()).unwrap();
    let replacement_locator = replacement_listener.locator().clone();
    let replacement_socket = daemon.join(&replacement_locator.endpoint);
    let store = DaemonRecordStore::new(FsRecordFile {
        path: daemon.join("daemon.json"),
    });
    let old = usagi_core::domain::daemon::DaemonRecord::new(4242);
    let replacement = usagi_core::domain::daemon::DaemonRecord {
        pid: old.pid,
        process_start_identity: old.process_start_identity.clone(),
        started_at: old.started_at + chrono::Duration::nanoseconds(1),
    };
    store.save(&replacement).unwrap();
    let ready = fresh_ipc_ready(data, &info);

    assert_eq!(
        ready.cleanup_if(&store, &old).unwrap(),
        StaleCleanup::Superseded
    );
    assert_eq!(store.load().unwrap(), Some(replacement));
    assert_eq!(
        usagi_daemon::infrastructure::unix_transport::read_locator(&daemon).unwrap(),
        replacement_locator
    );
    assert!(replacement_socket.exists());
    let client = usagi_daemon::infrastructure::unix_transport::connect_current(data).unwrap();
    let accepted = replacement_listener.accept().unwrap();
    drop((client, accepted, old_listener, replacement_listener));
}

#[test]
fn production_stop_reclaims_a_reused_pid_in_socket_first_order_without_signalling() {
    use std::mem::ManuallyDrop;

    let directory = tempfile::tempdir_in("/tmp").unwrap();
    let data = directory.path();
    let info = daemon_test_info();
    let daemon = data.join("daemon");
    let mut listener = ManuallyDrop::new(SecureUnixListener::bind(data, ipc_generation()).unwrap());
    let socket = daemon.join(&listener.locator().endpoint);
    let current = daemon.join("current.json");
    let socket_alias = socket.with_extension("alias");
    let store = DaemonRecordStore::new(FsRecordFile {
        path: daemon.join("daemon.json"),
    });

    // A live, unrelated process occupies the recorded pid, which is what the
    // OS leaves behind once a crashed owner's pid is handed out again. Only
    // the identity distinguishes it from the owner, so the record is
    // byte-identical to what the crashed daemon wrote apart from that field.
    let mut occupant = Command::new("sleep").arg("30").spawn().unwrap();
    let identity = ExactProcessControl
        .process_start_identity(occupant.id())
        .unwrap();
    let record = DaemonRecord::identified(occupant.id(), format!("{identity}-crashed-owner"));
    store.save(&record).unwrap();
    assert_eq!(
        ExactProcessControl.observe(&record),
        DaemonProcessObservation::IdentityMismatch
    );

    let stop = |ready: &IpcReady<'_>| {
        usagi_daemon::usecase::stop::stop(
            &store,
            &ExactProcessControl,
            &SigtermTerminator,
            &RealSleeper,
            ready,
            &info,
        )
    };

    // A second link to the socket makes its removal unsafe, so the reclaim
    // fails at its first step. The locator surviving that failure is what
    // pins the order: it is the commit fence, retired only after the socket,
    // so this crash point stays retryable through the retained record.
    std::fs::hard_link(&socket, &socket_alias).unwrap();
    let error = stop(&fresh_ipc_ready(data, &info)).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
    assert!(
        socket.exists(),
        "the socket step failed, so nothing committed"
    );
    assert!(current.exists(), "the locator commits after the socket");
    assert_eq!(store.load().unwrap(), Some(record));
    assert!(
        occupant.try_wait().unwrap().is_none(),
        "a failed reclaim must not signal the process holding the reused pid"
    );

    std::fs::remove_file(&socket_alias).unwrap();
    assert_eq!(
        stop(&fresh_ipc_ready(data, &info)).unwrap(),
        format!("{}: cleared stale daemon record", info.describe())
    );
    assert_eq!(store.load().unwrap(), None);
    assert!(!socket.exists());
    assert!(!current.exists());
    assert!(
        occupant.try_wait().unwrap().is_none(),
        "the reclaim completed with zero signals"
    );

    occupant.kill().unwrap();
    occupant.wait().unwrap();
    // SAFETY: reclaim removed only filesystem artifacts; dropping closes the
    // still-owned listener fd and its cleanup is idempotent.
    unsafe { ManuallyDrop::drop(&mut listener) };
}

#[test]
fn a_record_pid_that_cannot_name_a_process_reaches_no_signal_path() {
    // Neither boundary lets such a value become durable state, and the
    // terminator refuses it even if one were handed to it directly.
    let directory = tempfile::tempdir_in("/tmp").unwrap();
    let store = DaemonRecordStore::new(FsRecordFile {
        path: directory.path().join("daemon").join("daemon.json"),
    });
    for pid in [0, 1] {
        let record = DaemonRecord::identified(pid, "forged");
        assert_eq!(
            store.save(&record).unwrap_err().kind(),
            std::io::ErrorKind::InvalidInput
        );
        assert_eq!(
            SigtermTerminator.terminate(&record).unwrap_err().kind(),
            std::io::ErrorKind::InvalidInput
        );
    }
    assert_eq!(store.load().unwrap(), None);
}

#[test]
fn production_stop_preserves_a_superseded_stale_record() {
    let directory = tempfile::tempdir_in("/tmp").unwrap();
    let daemon = directory.path().join("daemon");
    let store = DaemonRecordStore::new(FsRecordFile {
        path: daemon.join("daemon.json"),
    });
    let record = usagi_core::domain::daemon::DaemonRecord::identified(2_000_000_000, "test:absent");
    store.save(&record).unwrap();

    let error = usagi_daemon::usecase::stop::stop(
        &store,
        &ExactProcessControl,
        &SigtermTerminator,
        &RealSleeper,
        &SupersededCleanup,
        &daemon_test_info(),
    )
    .unwrap_err();

    assert_eq!(error.kind(), std::io::ErrorKind::WouldBlock);
    assert_eq!(store.load().unwrap(), Some(record));
}

#[test]
fn shutdown_signal_closes_admission_before_wait_consumes_it() {
    const FIXTURE: &str = "USAGI_TEST_EARLY_DAEMON_SHUTDOWN_FLAG";
    if std::env::var_os(FIXTURE).is_none() {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "runtime::daemon::tests::shutdown_signal_closes_admission_before_wait_consumes_it",
                "--nocapture",
            ])
            .env(FIXTURE, "1")
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }

    let admission_closed = Arc::new(ShutdownRequest::new());
    let shutdown = SignalShutdown::new(Arc::clone(&admission_closed));
    shutdown.prepare().unwrap();
    signal_hook::low_level::raise(libc::SIGTERM).unwrap();

    assert!(admission_closed.is_requested());
}

#[test]
fn accept_worker_exit_wakes_shutdown_wait_without_an_os_signal() {
    const FIXTURE: &str = "USAGI_TEST_IPC_WORKER_EXIT_WAKE";
    if std::env::var_os(FIXTURE).is_none() {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "runtime::daemon::tests::accept_worker_exit_wakes_shutdown_wait_without_an_os_signal",
                "--nocapture",
            ])
            .env(FIXTURE, "1")
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }

    let admission_closed = Arc::new(ShutdownRequest::new());
    let shutdown = SignalShutdown::new(Arc::clone(&admission_closed));
    shutdown.prepare().unwrap();
    let worker_flag = Arc::clone(&admission_closed);
    let worker = std::thread::spawn(move || {
        let _exit = ShutdownOnIpcWorkerExit {
            shutdown: worker_flag,
        };
        panic!("injected accept-worker panic");
    });

    shutdown.wait().unwrap();

    assert!(admission_closed.is_requested());
    assert!(worker.join().is_err());
}

#[test]
fn dropping_a_shutdown_pipe_joins_its_writer_before_closing_descriptors() {
    let shutdown = Arc::new(ShutdownRequest::new());
    let pipe = ShutdownPipe::mirroring(&shutdown).unwrap();
    assert!(!shutdown.is_requested());

    drop(pipe);

    assert!(shutdown.is_requested());
}

struct FixedRefreshClock {
    calls: Arc<AtomicUsize>,
    shutdown_after: Option<(usize, Arc<ShutdownRequest>)>,
}

impl MonotonicClock for FixedRefreshClock {
    fn now_ms(&self) -> u64 {
        let call = self.calls.fetch_add(1, Ordering::AcqRel) + 1;
        if let Some((after, shutdown)) = &self.shutdown_after
            && call >= *after
        {
            shutdown.request();
        }
        0
    }
}

#[derive(Clone)]
struct CompositionGh {
    calls: Arc<AtomicUsize>,
    inventory: SharedPrInventory,
    unlocked_during_call: Arc<AtomicBool>,
}
impl GhProcessPort for CompositionGh {
    type Error = ();
    fn run(&mut self, _: &str, _: &[String], _: u64) -> Result<String, ()> {
        self.calls.fetch_add(1, Ordering::AcqRel);
        self.unlocked_during_call
            .store(self.inventory.try_lock().is_ok(), Ordering::Release);
        Ok("{\"title\":\"production\",\"state\":\"MERGED\",\"headRefOid\":\"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\"}".into())
    }
}

fn run_gh_shell(script: String, timeout_ms: u64) -> std::io::Result<String> {
    GhProcess.run("/bin/sh", &["-c".into(), script], timeout_ms)
}

fn repeated_gh_output(bytes: usize, stderr: bool) -> String {
    const CHUNK_BYTES: usize = 4 * 1024;
    let chunk = "x".repeat(CHUNK_BYTES);
    let full_chunks = bytes / CHUNK_BYTES;
    let remainder = bytes % CHUNK_BYTES;
    format!(
        "{}chunk='{chunk}'; i=0; while [ \"$i\" -lt {full_chunks} ]; do printf '%s' \"$chunk\"; i=$((i + 1)); done; printf '%.*s' {remainder} \"$chunk\"",
        if stderr { "exec 1>&2; " } else { "" }
    )
}

#[test]
fn gh_process_normalizes_every_unsafe_observation_without_raw_output() {
    assert_eq!(
        gh_process_result(ChildObservation::Success("public-json".into())).unwrap(),
        "public-json"
    );
    let timeout = gh_process_result(ChildObservation::TimedOut).unwrap_err();
    assert_eq!(timeout.kind(), std::io::ErrorKind::TimedOut);
    assert_eq!(timeout.to_string(), "PR provider timed out");

    for observation in [
        ChildObservation::SpawnFailed,
        ChildObservation::ExitFailure,
        ChildObservation::OutputTooLarge,
        ChildObservation::InvalidOutput,
        ChildObservation::EmptyOutput,
        ChildObservation::ObservationFailed,
    ] {
        let error = gh_process_result(observation).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::Other);
        assert_eq!(error.to_string(), "PR provider failed");
    }
}

#[test]
fn gh_process_enforces_each_stream_limit_and_safe_failures() {
    let stdout = run_gh_shell(repeated_gh_output(PR_PROVIDER_OUTPUT_LIMIT, false), 5_000).unwrap();
    assert_eq!(stdout.len(), PR_PROVIDER_OUTPUT_LIMIT);
    assert!(
        run_gh_shell(
            repeated_gh_output(PR_PROVIDER_OUTPUT_LIMIT + 1, false),
            5_000
        )
        .is_err()
    );

    let stderr = run_gh_shell(repeated_gh_output(PR_PROVIDER_OUTPUT_LIMIT, true), 5_000).unwrap();
    assert_eq!(stderr.len(), PR_PROVIDER_OUTPUT_LIMIT);
    assert!(
        run_gh_shell(
            repeated_gh_output(PR_PROVIDER_OUTPUT_LIMIT + 1, true),
            5_000
        )
        .is_err()
    );

    assert!(run_gh_shell("printf '\\377'".into(), 5_000).is_err());
    assert!(run_gh_shell("printf secret; exit 7".into(), 5_000).is_err());

    let started = Instant::now();
    assert!(
        run_gh_shell(
            "trap '' TERM; while :; do printf oversized; done".into(),
            5_000
        )
        .is_err()
    );
    assert!(started.elapsed() < Duration::from_secs(1));

    let timeout = run_gh_shell("trap '' TERM; while :; do :; done".into(), 30).unwrap_err();
    assert_eq!(timeout.kind(), std::io::ErrorKind::TimedOut);
}

#[test]
fn gh_process_cleans_a_descendant_holding_its_capture_pipe() {
    let fixture = tempfile::tempdir().unwrap();
    let pid_file = fixture.path().join("descendant-pid");
    let argv = vec![
        "-c".into(),
        "(trap '' TERM; while :; do :; done) & descendant=$!; printf '%s' \"$descendant\" > \"$1\"; printf done"
            .into(),
        "usagi-gh-fixture".into(),
        pid_file.to_string_lossy().into_owned(),
    ];
    let started = Instant::now();
    assert_eq!(GhProcess.run("/bin/sh", &argv, 5_000).unwrap(), "done");
    assert!(started.elapsed() < Duration::from_secs(1));

    let pid = std::fs::read_to_string(pid_file)
        .unwrap()
        .parse::<libc::pid_t>()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        // SAFETY: signal 0 observes only whether the fixture descendant remains.
        if unsafe { libc::kill(pid, 0) } == -1
            && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
        {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "fixture descendant {pid} was not cleaned up"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn structured_pr_report_enters_the_worker_session_inventory_idempotently() {
    let directory = tempfile::tempdir().unwrap();
    let session = SessionId::new();
    let inventory = Arc::new(Mutex::new(OutputPrProjector::new(FencedPrInventory::new(
        PrInventoryStore::new(directory.path()),
        GenerationRole::Active,
    ))));

    project_reported_pr(&inventory, Some(session), Some("#1")).unwrap();
    project_reported_pr(&inventory, None, Some("https://github.com/o/r/pull/1")).unwrap();
    assert_eq!(
        inventory.lock().unwrap().snapshot(session).unwrap().entries,
        [] as [usagi_core::domain::pr_inventory::PrEntry; 0]
    );

    project_reported_pr(
        &inventory,
        Some(session),
        Some("https://github.com/o/r/pull/1"),
    )
    .unwrap();
    project_reported_pr(
        &inventory,
        Some(session),
        Some("https://github.com/o/r/pull/1"),
    )
    .unwrap();

    let snapshot = inventory.lock().unwrap().snapshot(session).unwrap();
    assert_eq!(snapshot.entries.len(), 1);
    assert_eq!(
        snapshot.entries[0].identity.as_url(),
        "https://github.com/o/r/pull/1"
    );
    assert!(snapshot.entries[0].auto_open);
}

#[test]
fn structured_pr_projection_can_retry_after_a_fenced_write_failure() {
    let directory = tempfile::tempdir().unwrap();
    let session = SessionId::new();
    let refused = Arc::new(Mutex::new(OutputPrProjector::new(FencedPrInventory::new(
        PrInventoryStore::new(directory.path()),
        GenerationRole::Draining,
    ))));

    let error = project_reported_pr(
        &refused,
        Some(session),
        Some("https://github.com/o/r/pull/1"),
    )
    .unwrap_err();
    assert_eq!(
        error.code,
        usagi_core::infrastructure::ipc::ErrorCode::Unavailable
    );

    let active = Arc::new(Mutex::new(OutputPrProjector::new(FencedPrInventory::new(
        PrInventoryStore::new(directory.path()),
        GenerationRole::Active,
    ))));
    project_reported_pr(
        &active,
        Some(session),
        Some("https://github.com/o/r/pull/1"),
    )
    .unwrap();
    assert_eq!(
        active
            .lock()
            .unwrap()
            .snapshot(session)
            .unwrap()
            .entries
            .len(),
        1
    );
}

#[test]
fn production_pr_worker_rebuilds_publishes_without_locking_and_honors_shutdown() {
    let directory = tempfile::tempdir().unwrap();
    let session = SessionId::new();
    let identity =
        usagi_core::domain::pr_inventory::canonicalize("https://github.com/o/r/pull/493").unwrap();
    let inventory = Arc::new(Mutex::new(OutputPrProjector::new(FencedPrInventory::new(
        PrInventoryStore::new(directory.path()),
        GenerationRole::Active,
    ))));
    inventory
        .lock()
        .unwrap()
        .observe_committed(
            TerminalId::new(),
            Some(session),
            // The newline terminates the candidate. Without it the projector
            // carries the token into the next chunk instead of crediting a
            // token the output may not have finished writing.
            format!("{}\n", identity.as_url()).as_bytes(),
        )
        .unwrap();
    let shutdown = Arc::new(ShutdownRequest::new());
    let calls = Arc::new(AtomicUsize::new(0));
    let unlocked = Arc::new(AtomicBool::new(false));
    let handle = spawn_pr_refresh_worker(
        Arc::clone(&inventory),
        None,
        Arc::clone(&shutdown),
        CompositionGh {
            calls: Arc::clone(&calls),
            inventory: Arc::clone(&inventory),
            unlocked_during_call: Arc::clone(&unlocked),
        },
        FixedRefreshClock {
            calls: Arc::new(AtomicUsize::new(0)),
            shutdown_after: Some((3, Arc::clone(&shutdown))),
        },
        Duration::from_millis(1),
    )
    .unwrap();
    handle.join().unwrap();
    assert_eq!(calls.load(Ordering::Acquire), 1);
    assert!(unlocked.load(Ordering::Acquire));
    let snapshot = inventory.lock().unwrap().snapshot(session).unwrap();
    assert_eq!(snapshot.entries[0].title.as_deref(), Some("production"));

    let cancelled = Arc::new(ShutdownRequest::new());
    cancelled.request();
    let cancelled_calls = Arc::new(AtomicUsize::new(0));
    let handle = spawn_pr_refresh_worker(
        Arc::clone(&inventory),
        None,
        Arc::clone(&cancelled),
        CompositionGh {
            calls: Arc::clone(&cancelled_calls),
            inventory,
            unlocked_during_call: Arc::new(AtomicBool::new(false)),
        },
        FixedRefreshClock {
            calls: Arc::new(AtomicUsize::new(0)),
            shutdown_after: None,
        },
        Duration::from_millis(1),
    )
    .unwrap();
    handle.join().unwrap();
    assert_eq!(cancelled_calls.load(Ordering::Acquire), 0);
}

/// A teardown journal whose pending set drains as it is finalized, plus a
/// scripted effect failure, so the worker's logging arms are both exercised.
struct FakeTeardownJournal {
    pending: Arc<Mutex<Vec<usagi_daemon::usecase::session_teardown::PendingTeardown>>>,
    pending_calls: Arc<AtomicUsize>,
    finalize_error: Option<String>,
}
impl TeardownJournal for FakeTeardownJournal {
    fn pending(&self) -> usagi_daemon::usecase::session_teardown::PendingTeardowns {
        let items = self.pending.lock().unwrap().clone();
        self.pending_calls.fetch_add(1, Ordering::AcqRel);
        usagi_daemon::usecase::session_teardown::PendingTeardowns {
            items,
            incomplete: false,
        }
    }
    fn finish(
        &self,
        teardown: &usagi_daemon::usecase::session_teardown::PendingTeardown,
        _outcome: Result<(), String>,
    ) -> Result<(), String> {
        if let Some(error) = &self.finalize_error {
            return Err(error.clone());
        }
        self.pending
            .lock()
            .unwrap()
            .retain(|pending| pending.name != teardown.name);
        Ok(())
    }
}

struct FakeTeardownEffect {
    torn_down: Arc<Mutex<Vec<String>>>,
    shutdown: Arc<ShutdownRequest>,
    shutdown_after: usize,
}
impl TeardownEffect for FakeTeardownEffect {
    fn tear_down(
        &self,
        teardown: &usagi_daemon::usecase::session_teardown::PendingTeardown,
    ) -> Result<(), String> {
        let mut torn_down = self.torn_down.lock().unwrap();
        torn_down.push(teardown.name.clone());
        if torn_down.len() == self.shutdown_after {
            self.shutdown.request();
        }
        Err("worktree is busy".into())
    }
}

#[test]
fn production_teardown_worker_drains_an_admitted_removal_and_honors_shutdown() {
    let pending = Arc::new(Mutex::new(Vec::new()));
    let pending_calls = Arc::new(AtomicUsize::new(0));
    let shutdown = Arc::new(ShutdownRequest::new());
    let torn_down = Arc::new(Mutex::new(Vec::new()));
    let signal = Arc::new(TeardownSignal::new());

    let handle = spawn_session_teardown_worker(
        FakeTeardownJournal {
            pending: Arc::clone(&pending),
            pending_calls: Arc::clone(&pending_calls),
            finalize_error: Some("session lifecycle owner is unavailable".into()),
        },
        FakeTeardownEffect {
            torn_down: Arc::clone(&torn_down),
            shutdown: Arc::clone(&shutdown),
            shutdown_after: 1,
        },
        Arc::clone(&signal),
        Arc::clone(&shutdown),
        Duration::from_millis(1),
    )
    .unwrap();

    while pending_calls.load(Ordering::Acquire) == 0 {
        std::thread::yield_now();
    }
    pending
        .lock()
        .unwrap()
        .push(usagi_daemon::usecase::session_teardown::PendingTeardown {
            session_id: SessionId::new(),
            operation_id: usagi_core::domain::id::OperationId::new(),
            name: "one".into(),
            repository_root: PathBuf::from("/repo"),
            data_home: PathBuf::from("/data"),
            session_container: PathBuf::from("/repo/.usagi/sessions"),
            session_root: PathBuf::from("/repo/.usagi/sessions/one"),
            force: false,
            delete_branch: false,
            branch_scope: usagi_core::domain::session_lifecycle::SessionBranchScope::SessionOnly,
            branch_name: None,
            force_delete_branch: false,
            merged_head_oid: None,
        });
    signal.notify();
    handle.join().unwrap();

    assert_eq!(torn_down.lock().unwrap().as_slice(), ["one"]);
    assert_eq!(pending.lock().unwrap().len(), 1);
    assert_eq!(pending_calls.load(Ordering::Acquire), 2);

    // A worker started under shutdown takes no work at all.
    let already_stopped = Arc::new(ShutdownRequest::new());
    already_stopped.request();
    let untouched = Arc::new(Mutex::new(Vec::new()));
    spawn_session_teardown_worker(
        FakeTeardownJournal {
            pending: Arc::clone(&pending),
            pending_calls: Arc::new(AtomicUsize::new(0)),
            finalize_error: None,
        },
        FakeTeardownEffect {
            torn_down: Arc::clone(&untouched),
            shutdown: Arc::clone(&already_stopped),
            shutdown_after: 1,
        },
        signal,
        already_stopped,
        Duration::from_millis(1),
    )
    .unwrap()
    .join()
    .unwrap();
    assert!(untouched.lock().unwrap().is_empty());
}

#[test]
fn production_teardown_worker_does_not_reread_an_idle_journal_on_each_tick() {
    let pending_calls = Arc::new(AtomicUsize::new(0));
    let shutdown = Arc::new(ShutdownRequest::new());
    let handle = spawn_session_teardown_worker(
        FakeTeardownJournal {
            pending: Arc::new(Mutex::new(Vec::new())),
            pending_calls: Arc::clone(&pending_calls),
            finalize_error: None,
        },
        FakeTeardownEffect {
            torn_down: Arc::new(Mutex::new(Vec::new())),
            shutdown: Arc::clone(&shutdown),
            shutdown_after: 1,
        },
        Arc::new(TeardownSignal::new()),
        Arc::clone(&shutdown),
        Duration::from_millis(1),
    )
    .unwrap();

    while pending_calls.load(Ordering::Acquire) == 0 {
        std::thread::yield_now();
    }
    std::thread::sleep(Duration::from_millis(10));
    assert_eq!(pending_calls.load(Ordering::Acquire), 1);

    shutdown.request();
    handle.join().unwrap();
}

#[test]
fn production_teardown_worker_retries_unreadable_workspaces_without_blocking_healthy_ones() {
    use usagi_core::domain::id::OperationId;
    use usagi_core::infrastructure::ipc::SessionAction;

    // Both admissions precede startup. The healthy workspace restores the
    // other's unreadable journal, without notifying the worker a second time.
    struct RepairOnRemoval {
        state: PathBuf,
        saved: Vec<u8>,
        observed: std::sync::mpsc::Sender<String>,
    }
    impl TeardownEffect for RepairOnRemoval {
        fn tear_down(&self, teardown: &PendingTeardown) -> Result<(), String> {
            if teardown.name == "healthy" {
                std::fs::write(&self.state, &self.saved).unwrap();
            }
            self.observed.send(teardown.name.clone()).unwrap();
            Ok(())
        }
    }

    let temporary = tempfile::tempdir().unwrap();
    let base = temporary.path().canonicalize().unwrap();
    let data = base.join("data");
    let daemon_dir = data.join("daemon");
    ensure_private_dir_all(&daemon_dir).unwrap();
    let tenants = Arc::new(TenantRegistry::new(
        daemon_dir,
        FileWorkspaceFences {
            singleton: None,
            pid: std::process::id(),
        },
        SystemTenantOpener {
            data_home: data,
            generation: DaemonGeneration::new(),
        },
        DEFAULT_TENANT_LIMIT,
    ));
    let admit = |name: &str| {
        let root = base.join(name);
        std::fs::create_dir(&root).unwrap();
        let tenant = tenants.adopt(&root).unwrap();
        let payload = serde_json::json!({"name":name});
        tenant
            .runtime()
            .lock()
            .unwrap()
            .handle(
                SessionAction::Create,
                &OperationId::new().to_string(),
                &payload,
            )
            .unwrap();
        perform_remove_with_merged_head(
            tenant.runtime(),
            &TeardownSignal::new(),
            &OperationId::new().to_string(),
            &payload,
            None,
        )
        .unwrap();
        tenant.state_dir().join("sessions.json")
    };
    let state = admit("recover");
    admit("healthy");
    let saved = std::fs::read(&state).unwrap();
    std::fs::write(&state, "unreadable").unwrap();
    let (observed, removed) = std::sync::mpsc::channel();
    let shutdown = Arc::new(ShutdownRequest::new());
    let handle = spawn_session_teardown_worker(
        workers::WorkspacesTeardown {
            workspaces: tenants,
        },
        RepairOnRemoval {
            state,
            saved,
            observed,
        },
        Arc::new(TeardownSignal::new()),
        Arc::clone(&shutdown),
        Duration::from_millis(1),
    )
    .unwrap();
    let first = removed.recv_timeout(Duration::from_secs(3));
    let second = removed.recv_timeout(Duration::from_secs(3));
    shutdown.request();
    handle.join().unwrap();
    assert_eq!(first.as_deref(), Ok("healthy"));
    assert_eq!(second.as_deref(), Ok("recover"));
}

#[test]
fn production_teardown_worker_retries_a_failed_finalization_on_the_tick() {
    let pending = Arc::new(Mutex::new(vec![
        usagi_daemon::usecase::session_teardown::PendingTeardown {
            session_id: SessionId::new(),
            operation_id: usagi_core::domain::id::OperationId::new(),
            name: "one".into(),
            repository_root: PathBuf::from("/repo"),
            data_home: PathBuf::from("/data"),
            session_container: PathBuf::from("/repo/.usagi/sessions"),
            session_root: PathBuf::from("/repo/.usagi/sessions/one"),
            force: false,
            delete_branch: false,
            branch_scope: usagi_core::domain::session_lifecycle::SessionBranchScope::SessionOnly,
            branch_name: None,
            force_delete_branch: false,
            merged_head_oid: None,
        },
    ]));
    let pending_calls = Arc::new(AtomicUsize::new(0));
    let shutdown = Arc::new(ShutdownRequest::new());
    let torn_down = Arc::new(Mutex::new(Vec::new()));

    spawn_session_teardown_worker(
        FakeTeardownJournal {
            pending,
            pending_calls: Arc::clone(&pending_calls),
            finalize_error: Some("session lifecycle owner is unavailable".into()),
        },
        FakeTeardownEffect {
            torn_down: Arc::clone(&torn_down),
            shutdown: Arc::clone(&shutdown),
            shutdown_after: 2,
        },
        Arc::new(TeardownSignal::new()),
        shutdown,
        Duration::from_millis(1),
    )
    .unwrap()
    .join()
    .unwrap();

    assert_eq!(torn_down.lock().unwrap().as_slice(), ["one", "one"]);
    assert_eq!(pending_calls.load(Ordering::Acquire), 2);
}

#[test]
fn automatic_orphan_cleanup_ticks_until_shutdown() {
    let shutdown = Arc::new(ShutdownRequest::new());
    let calls = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&calls);
    let stop = Arc::clone(&shutdown);
    let worker = spawn_orphan_cleanup_worker(
        move || {
            if observed.fetch_add(1, Ordering::AcqRel) + 1 == 2 {
                stop.request();
            }
        },
        Arc::clone(&shutdown),
        Duration::from_millis(1),
    )
    .unwrap();

    worker.join().unwrap();
    assert_eq!(calls.load(Ordering::Acquire), 2);

    let already_stopped = Arc::new(ShutdownRequest::new());
    already_stopped.request();
    let untouched = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&untouched);
    spawn_orphan_cleanup_worker(
        move || {
            observed.fetch_add(1, Ordering::AcqRel);
        },
        already_stopped,
        Duration::from_millis(1),
    )
    .unwrap()
    .join()
    .unwrap();
    assert_eq!(untouched.load(Ordering::Acquire), 0);
}

#[test]
fn the_idle_sleep_pass_follows_the_global_threshold_and_reports_only_effects() {
    use usagi_core::domain::settings::{AgentIdleSleepHours, Settings};
    use usagi_core::infrastructure::ipc::{ErrorCode, ProtocolError};

    let temporary = tempfile::tempdir().unwrap();
    let agent = empty_agent_runtime(DispatchStore::new(temporary.path()));
    // The default threshold runs a pass; with no idle Agent it stays silent.
    assert_eq!(workers::sleep_idle_agents(temporary.path(), &agent), None);

    Storage::new(temporary.path())
        .save_settings(&Settings {
            agent_idle_sleep_hours: AgentIdleSleepHours::new(0).unwrap(),
            ..Settings::default()
        })
        .unwrap();
    assert_eq!(workers::sleep_idle_agents(temporary.path(), &agent), None);

    // A document that cannot be read may hide a disabled threshold.
    std::fs::write(temporary.path().join("settings.json"), b"{").unwrap();
    assert_eq!(workers::sleep_idle_agents(temporary.path(), &agent), None);

    assert_eq!(workers::idle_sleep_report(24, Ok(0)), None);
    let slept = workers::idle_sleep_report(24, Ok(2)).unwrap();
    assert!(slept.contains("slept 2") && slept.contains("24h"));
    let deferred = workers::idle_sleep_report(
        24,
        Err(ProtocolError::new(ErrorCode::Unavailable, "reap failed")),
    )
    .unwrap();
    assert!(deferred.contains("deferred") && deferred.contains("reap failed"));
}

#[test]
fn the_idle_close_pass_follows_its_own_global_threshold_and_logs_each_close() {
    use usagi_core::domain::id::{TerminalId, TerminalRef, WorktreeId};
    use usagi_core::domain::settings::{Settings, TerminalIdleCloseHours};
    use usagi_daemon::usecase::generic_terminal::{IdleTerminalClose, IdleTerminalCloseReport};

    let temporary = tempfile::tempdir_in("/tmp").unwrap();
    let data = temporary.path().join("data");
    let root = temporary.path().join("workspace");
    let daemon_dir = data.join("daemon");
    std::fs::create_dir_all(&root).unwrap();
    ensure_private_dir_all(&daemon_dir).unwrap();
    let generation = DaemonGeneration::new();
    let tenants = Arc::new(TenantRegistry::new(
        daemon_dir,
        FileWorkspaceFences {
            singleton: None,
            pid: std::process::id(),
        },
        SystemTenantOpener {
            data_home: data.clone(),
            generation,
        },
        DEFAULT_TENANT_LIMIT,
    ));
    let children = Arc::new(SpawnedChildren::default());
    let terminal = new_terminal_runtime(
        &data,
        generation,
        root,
        DaemonPty::new(
            Arc::new(TerminalPipelineMetrics::default()),
            Arc::clone(&children),
            Arc::new(ShutdownRequest::new()),
        )
        .0,
        tenants as Workspaces,
        Arc::new(UserEnvironment::new(data.clone(), OpCli)),
        usagi_daemon::usecase::terminal_retention_ipc::SharedTerminalRetention::new(),
        &children,
        false,
        GENERIC_TERMINAL_LIMIT,
    )
    .unwrap();

    // The default threshold runs a pass; with no terminal it has nothing to log.
    assert_eq!(
        workers::close_idle_terminals(&data, &terminal),
        Some(Vec::new())
    );

    // Disabling the Terminal threshold leaves the Agent one alone. The pass
    // still reaches the owner, which finishes closes it could not save, and
    // closes nothing new.
    Storage::new(&data)
        .save_settings(&Settings {
            terminal_idle_close_hours: TerminalIdleCloseHours::new(0).unwrap(),
            ..Settings::default()
        })
        .unwrap();
    assert_eq!(
        workers::close_idle_terminals(&data, &terminal),
        Some(Vec::new())
    );

    // A document that cannot be read may hide a disabled threshold.
    std::fs::write(data.join("settings.json"), b"{").unwrap();
    assert_eq!(
        workers::close_idle_terminals(&data, &terminal),
        Some(Vec::new())
    );

    assert_eq!(
        workers::idle_close_report(24, &IdleTerminalCloseReport::default()),
        Vec::<String>::new()
    );
    let session = SessionId::new();
    let reference = |session_id| TerminalRef {
        daemon_generation: generation,
        terminal_id: TerminalId::new(),
        workspace_id: WorkspaceId::new(),
        session_id,
        worktree_id: WorktreeId::new(),
    };
    let in_session = reference(Some(session));
    let at_root = reference(None);
    let lines = workers::idle_close_report(
        24,
        &IdleTerminalCloseReport {
            closed: vec![
                IdleTerminalClose {
                    terminal: in_session.clone(),
                    idle: Duration::from_mins(25 * 60 + 7),
                },
                IdleTerminalClose {
                    terminal: at_root,
                    idle: Duration::from_hours(24),
                },
            ],
            deferred: 2,
        },
    );
    assert_eq!(lines.len(), 3);
    assert!(lines[0].starts_with("closed idle Terminal: "));
    assert!(lines[0].contains(&format!("session={}", session.as_str())));
    assert!(lines[0].contains(&format!("terminal={}", in_session.terminal_id.as_str())));
    assert!(lines[0].ends_with("idle=25h07m threshold=24h"));
    assert!(lines[1].contains("session=workspace-root"));
    assert!(lines[1].ends_with("idle=24h00m threshold=24h"));
    assert!(lines[2].contains("deferred for 2 terminal(s)"));
}

#[test]
fn kept_alive_sessions_and_sleep_dispatch_helpers_honor_keep_alive_flags() {
    use usagi_core::infrastructure::ipc::SessionAction;
    use usagi_daemon::usecase::session_runtime::SessionRuntimeError;

    let temporary = tempfile::tempdir_in("/tmp").unwrap();
    let data = temporary.path().join("data");
    let repo = temporary.path().join("repo");
    let daemon_dir = data.join("daemon");
    std::fs::create_dir_all(&repo).unwrap();
    ensure_private_dir_all(&daemon_dir).unwrap();
    let git = |args: &[&str]| {
        let status = std::process::Command::new("git")
            .current_dir(&repo)
            .args(args)
            .status()
            .expect("git");
        assert!(status.success(), "git {args:?} failed");
    };
    git(&["init", "-b", "main"]);
    git(&["config", "user.name", "Test"]);
    git(&["config", "user.email", "test@example.com"]);
    std::fs::write(repo.join("a.txt"), "hello\n").unwrap();
    git(&["add", "a.txt"]);
    git(&["commit", "-m", "init"]);

    let generation = DaemonGeneration::new();
    let tenants = Arc::new(TenantRegistry::new(
        daemon_dir,
        FileWorkspaceFences {
            singleton: None,
            pid: std::process::id(),
        },
        SystemTenantOpener {
            data_home: data.clone(),
            generation,
        },
        DEFAULT_TENANT_LIMIT,
    ));
    let root = paths::canonical_workspace_root(&repo).unwrap();
    let tenant = tenants.adopt_initial(&root).unwrap();
    let create = |name: &str| {
        let op = usagi_core::domain::id::OperationId::new().to_string();
        let reply = tenant
            .runtime()
            .lock()
            .unwrap()
            .handle(
                SessionAction::Create,
                &op,
                &serde_json::json!({"name": name}),
            )
            .unwrap();
        let row = reply.body["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["name"] == name)
            .unwrap();
        serde_json::from_value::<SessionId>(row["session_id"].clone()).unwrap()
    };
    let alpha = create("alpha");
    let beta = create("beta");

    let workspaces: Workspaces = tenants;
    assert_eq!(
        workers::kept_alive_sessions(&workspaces),
        Some(std::collections::BTreeSet::new())
    );

    dispatch::session::set_session_keep_alive(tenant.runtime(), alpha, true).unwrap();
    assert_eq!(
        workers::kept_alive_sessions(&workspaces),
        Some(std::collections::BTreeSet::from([alpha]))
    );
    assert_eq!(
        SessionScopeResolver::kept_alive_sessions(&SharedScopeResolver(workspaces.clone())),
        Some(std::collections::BTreeSet::from([alpha]))
    );

    let agent = empty_agent_runtime(DispatchStore::new(&data));
    // `beta` is sleepable (no live Agent -> skipped_sessions == 1), `alpha` is exempt.
    assert_eq!(
        dispatch::session::sleep_all_sessions(tenant.runtime(), &agent).unwrap(),
        (0, 0, 1)
    );
    // Single-session sleep on a session with no live Agent surfaces Delivery error.
    assert!(matches!(
        dispatch::session::sleep_single_session(&agent, beta),
        Err(SessionRuntimeError::Delivery(_))
    ));

    dispatch::session::set_session_keep_alive(tenant.runtime(), alpha, false).unwrap();
    assert_eq!(
        workers::kept_alive_sessions(&workspaces),
        Some(std::collections::BTreeSet::new())
    );
    assert_eq!(
        dispatch::session::sleep_all_sessions(tenant.runtime(), &agent).unwrap(),
        (0, 0, 2)
    );

    // Corrupting the workspace session lifecycle store fails closed (`None`).
    std::fs::write(tenant.state_dir().join("sessions.json"), "{invalid json").unwrap();
    assert_eq!(workers::kept_alive_sessions(&workspaces), None);
    assert_eq!(
        SessionScopeResolver::kept_alive_sessions(&SharedScopeResolver(workspaces.clone())),
        None
    );
}

#[test]
fn workspace_idle_reapers_honor_keep_alive_and_fail_closed_safely() {
    use usagi_core::domain::settings::{AgentIdleSleepHours, Settings, TerminalIdleCloseHours};

    let temporary = tempfile::tempdir_in("/tmp").unwrap();
    let data = temporary.path().join("data");
    let repo = temporary.path().join("repo");
    let daemon_dir = data.join("daemon");
    std::fs::create_dir_all(&repo).unwrap();
    ensure_private_dir_all(&daemon_dir).unwrap();
    let generation = DaemonGeneration::new();
    let tenants = Arc::new(TenantRegistry::new(
        daemon_dir,
        FileWorkspaceFences {
            singleton: None,
            pid: std::process::id(),
        },
        SystemTenantOpener {
            data_home: data.clone(),
            generation,
        },
        DEFAULT_TENANT_LIMIT,
    ));
    let root = paths::canonical_workspace_root(&repo).unwrap();
    let tenant = tenants.adopt_initial(&root).unwrap();
    let workspaces: Workspaces = tenants;

    let agent = empty_agent_runtime(DispatchStore::new(&data));
    let children = Arc::new(SpawnedChildren::default());
    let terminal = new_terminal_runtime(
        &data,
        generation,
        root,
        DaemonPty::new(
            Arc::new(TerminalPipelineMetrics::default()),
            Arc::clone(&children),
            Arc::new(ShutdownRequest::new()),
        )
        .0,
        Arc::clone(&workspaces),
        Arc::new(UserEnvironment::new(data.clone(), OpCli)),
        usagi_daemon::usecase::terminal_retention_ipc::SharedTerminalRetention::new(),
        &children,
        false,
        GENERIC_TERMINAL_LIMIT,
    )
    .unwrap();

    // Valid settings + valid workspace keep-alive read.
    assert_eq!(
        workers::sleep_idle_agents_for_workspaces(&data, &agent, &workspaces),
        None
    );
    assert_eq!(
        workers::close_idle_terminals_for_workspaces(&data, &terminal, &workspaces),
        Some(Vec::new())
    );

    // Corrupting sessions.json makes kept_alive_sessions return None:
    // agent idle sleep fails closed (None), while terminal pass still reaches
    // the owner with threshold=None so finish_unsaved_closes is not starved.
    std::fs::write(tenant.state_dir().join("sessions.json"), "{invalid json").unwrap();
    assert_eq!(
        workers::sleep_idle_agents_for_workspaces(&data, &agent, &workspaces),
        None
    );
    assert_eq!(
        workers::close_idle_terminals_for_workspaces(&data, &terminal, &workspaces),
        Some(Vec::new())
    );

    // Disabled thresholds and unreadable settings fail closed cleanly.
    Storage::new(&data)
        .save_settings(&Settings {
            agent_idle_sleep_hours: AgentIdleSleepHours::new(0).unwrap(),
            terminal_idle_close_hours: TerminalIdleCloseHours::new(0).unwrap(),
            ..Settings::default()
        })
        .unwrap();
    assert_eq!(
        workers::sleep_idle_agents_for_workspaces(&data, &agent, &workspaces),
        None
    );
    assert_eq!(
        workers::close_idle_terminals_for_workspaces(&data, &terminal, &workspaces),
        Some(Vec::new())
    );

    std::fs::write(data.join("settings.json"), b"{").unwrap();
    assert_eq!(
        workers::sleep_idle_agents_for_workspaces(&data, &agent, &workspaces),
        None
    );
    assert_eq!(
        workers::close_idle_terminals_for_workspaces(&data, &terminal, &workspaces),
        Some(Vec::new())
    );
}

#[test]
fn resolve_wait_exit_status_returns_code_or_logs_error() {
    let sample_ref = usagi_core::domain::id::TerminalRef {
        daemon_generation: DaemonGeneration::new(),
        terminal_id: usagi_core::domain::id::TerminalId::new(),
        workspace_id: WorkspaceId::new(),
        session_id: None,
        worktree_id: usagi_core::domain::id::WorktreeId::new(),
    };
    assert_eq!(
        super::pty::resolve_wait_exit_status("Agent", &sample_ref, Ok(0)),
        Some(0)
    );
    assert_eq!(
        super::pty::resolve_wait_exit_status(
            "terminal",
            &sample_ref,
            Err(std::io::Error::other("waitpid failed")),
        ),
        None
    );
}

#[test]
fn sleep_and_keep_alive_parsers_trim_and_reject_blank_names() {
    use usagi_daemon::usecase::session_runtime::SessionRuntimeError;

    assert_eq!(
        dispatch::session::parse_sleep_request(&serde_json::json!({"name": " alpha "}), false),
        Ok(dispatch::session::SleepRequest::Named("alpha".to_owned()))
    );
    assert!(matches!(
        dispatch::session::parse_sleep_request(&serde_json::json!({"name": "   "}), false),
        Err(SessionRuntimeError::InvalidRequest)
    ));
    assert_eq!(
        dispatch::session::parse_keep_alive_request(
            &serde_json::json!({"name": " alpha ", "keep_alive": true}),
            false,
        ),
        Ok(("alpha".to_owned(), true))
    );
    assert!(matches!(
        dispatch::session::parse_keep_alive_request(
            &serde_json::json!({"name": "  ", "keep_alive": true}),
            false,
        ),
        Err(SessionRuntimeError::InvalidRequest)
    ));
}

#[test]
fn automatic_orphan_cleanup_is_fenced_by_the_active_control_lease() {
    let gate = AdmissionGate::new(DaemonGeneration::new(), GenerationRole::Active);
    let lease = active_cleanup_lease(&gate).expect("active generation admits cleanup");
    assert_eq!(gate.outstanding(LeaseClass::ActiveControl), 1);
    drop(lease);
    assert_eq!(gate.outstanding(LeaseClass::ActiveControl), 0);

    gate.close(LeaseClass::ActiveControl);
    gate.await_drain(LeaseClass::ActiveControl).unwrap();
    assert!(active_cleanup_lease(&gate).is_none());
}

/// Prepares `<data>/daemon` with an acquired instance lock and a registered
/// owner record, exactly as `serve` leaves it before publishing, and returns
/// the production custody probe built from that state.
fn custody_fixture(data_dir: &Path) -> (FileInstanceLock, DaemonRecord, FsCustodyProbe) {
    let daemon_dir = data_dir.join("daemon");
    ensure_private_dir_all(&daemon_dir).unwrap();
    let lock = FileInstanceLock {
        path: daemon_dir.join("daemon.lock"),
        held: RefCell::new(None),
    };
    assert!(lock.acquire().unwrap());
    let record = FsRecordFile {
        path: daemon_dir.join("daemon.json"),
    };
    let owner = DaemonRecord::identified(std::process::id(), "custody:test");
    DaemonRecordStore::new(FsRecordFile {
        path: daemon_dir.join("daemon.json"),
    })
    .save(&owner)
    .unwrap();
    let probe = FsCustodyProbe {
        locked: lock.locked_inode(),
        lock_path: daemon_dir.join("daemon.lock"),
        record,
    };
    (lock, owner, probe)
}

fn custody_worker(
    probe: FsCustodyProbe,
    owner: DaemonRecord,
    data_dir: &Path,
    shutdown: &Arc<ShutdownRequest>,
) -> std::thread::JoinHandle<()> {
    spawn_custody_worker(
        probe,
        owner,
        data_dir.to_path_buf(),
        AdmissionGate::new(DaemonGeneration::new(), GenerationRole::Active),
        Arc::clone(shutdown),
        Duration::from_millis(5),
    )
    .unwrap()
}

fn wait_for_request(shutdown: &ShutdownRequest, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if shutdown.is_requested() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    shutdown.is_requested()
}

#[test]
fn production_custody_probe_observes_the_locked_inode_and_the_owner_record() {
    let home = tempfile::tempdir_in("/tmp").unwrap();
    let (lock, owner, probe) = custody_fixture(home.path());
    let daemon_dir = home.path().join("daemon");

    assert_eq!(
        usagi_daemon::usecase::custody::evaluate(&probe, &owner).unwrap(),
        Custody::Held
    );

    // Replacing the pathname cannot forge the identity: it is read from the
    // descriptor this process locked, not from the path.
    let replacement = daemon_dir.join("replacement.lock");
    std::fs::write(&replacement, "").unwrap();
    std::fs::rename(&replacement, daemon_dir.join("daemon.lock")).unwrap();
    assert_eq!(
        usagi_daemon::usecase::custody::evaluate(&probe, &owner).unwrap(),
        Custody::Lost(usagi_daemon::usecase::custody::CustodyLoss::LockInodeReplaced)
    );
    drop(lock);

    // A malformed record is an undecidable observation, never a loss.
    std::fs::write(daemon_dir.join("daemon.json"), "not json").unwrap();
    std::fs::remove_file(daemon_dir.join("daemon.lock")).unwrap();
    std::fs::write(daemon_dir.join("daemon.lock"), "").unwrap();
    let unobserved = FsCustodyProbe {
        locked: None,
        lock_path: daemon_dir.join("daemon.lock"),
        record: FsRecordFile {
            path: daemon_dir.join("daemon.json"),
        },
    };
    assert!(usagi_daemon::usecase::custody::evaluate(&unobserved, &owner).is_err());
}

#[test]
fn production_custody_worker_requests_shutdown_when_the_lock_path_disappears() {
    let home = tempfile::tempdir_in("/tmp").unwrap();
    let (lock, owner, probe) = custody_fixture(home.path());
    let shutdown = Arc::new(ShutdownRequest::new());
    let handle = custody_worker(probe, owner, home.path(), &shutdown);

    // A live daemon keeps serving across ticks.
    assert!(!wait_for_request(&shutdown, Duration::from_millis(50)));

    std::fs::remove_file(home.path().join("daemon/daemon.lock")).unwrap();
    assert!(wait_for_request(&shutdown, Duration::from_secs(5)));
    handle.join().unwrap();
    drop(lock);
}

#[test]
fn production_custody_worker_requests_shutdown_when_another_owner_takes_the_record() {
    let home = tempfile::tempdir_in("/tmp").unwrap();
    let (lock, owner, probe) = custody_fixture(home.path());
    let shutdown = Arc::new(ShutdownRequest::new());
    let handle = custody_worker(probe, owner, home.path(), &shutdown);

    DaemonRecordStore::new(FsRecordFile {
        path: home.path().join("daemon/daemon.json"),
    })
    .save(&DaemonRecord::identified(4321, "custody:replacement"))
    .unwrap();
    assert!(wait_for_request(&shutdown, Duration::from_secs(5)));
    handle.join().unwrap();
    drop(lock);
}

#[test]
fn draining_custody_ignores_the_record_transferred_to_its_successor() {
    let home = tempfile::tempdir_in("/tmp").unwrap();
    let (lock, owner, probe) = custody_fixture(home.path());
    let shutdown = Arc::new(ShutdownRequest::new());
    let gate = AdmissionGate::new(DaemonGeneration::new(), GenerationRole::Active);
    gate.close(LeaseClass::ActiveControl);
    gate.await_drain(LeaseClass::ActiveControl).unwrap();
    gate.enter_draining().unwrap();
    let handle = spawn_custody_worker(
        probe,
        owner,
        home.path().to_path_buf(),
        gate,
        Arc::clone(&shutdown),
        Duration::from_millis(5),
    )
    .unwrap();

    DaemonRecordStore::new(FsRecordFile {
        path: home.path().join("daemon/daemon.json"),
    })
    .save(&DaemonRecord::identified(4321, "custody:successor"))
    .unwrap();
    assert!(!wait_for_request(&shutdown, Duration::from_millis(50)));
    shutdown.request();
    handle.join().unwrap();
    drop(lock);
}

#[test]
fn production_custody_worker_stops_at_an_already_requested_shutdown() {
    let home = tempfile::tempdir_in("/tmp").unwrap();
    let (lock, owner, probe) = custody_fixture(home.path());
    let shutdown = Arc::new(ShutdownRequest::new());
    shutdown.request();
    custody_worker(probe, owner, home.path(), &shutdown)
        .join()
        .unwrap();
    // The record and lock were left untouched by the supervisor itself.
    assert!(home.path().join("daemon/daemon.json").is_file());
    drop(lock);
}

#[test]
fn a_deleted_data_directory_makes_endpoint_and_record_cleanup_a_successful_no_op() {
    let home = tempfile::tempdir_in("/tmp").unwrap();
    let data_dir = home.path().join("local");
    let (lock, owner, _) = custody_fixture(&data_dir);
    let record = FsRecordFile {
        path: data_dir.join("daemon/daemon.json"),
    };
    let contents = serde_json::to_string(&owner).unwrap();
    let info = daemon_test_info();
    let ready = fresh_ipc_ready(&data_dir, &info);

    drop(lock);
    std::fs::remove_dir_all(&data_dir).unwrap();

    // Neither step re-creates the released tree, and both succeed so the
    // daemon exits through its ordinary path rather than failing closed.
    DaemonReady::retire(&ready).unwrap();
    assert!(!RecordFile::remove_if(&record, &contents).unwrap());
    assert!(!data_dir.exists());
}

#[test]
fn accepted_stream_observes_peer_close_behind_buffered_data() {
    let (server, mut peer) = std::os::unix::net::UnixStream::pair().unwrap();
    let connection = AcceptedStream::new(server);

    std::io::Write::write_all(&mut peer, b"pipelined request").unwrap();
    drop(peer);

    // The close is observed through `poll`, so it lands when the kernel has
    // processed the peer's exit rather than when `drop` returns. A single
    // sample turns that ordinary scheduling delay into a failure on a loaded
    // machine, so the observation is driven until it lands.
    let deadline = Instant::now() + Duration::from_secs(5);
    while !connection.peer_disconnected() {
        assert!(
            Instant::now() < deadline,
            "the peer close was never observed"
        );
        std::thread::yield_now();
    }
}

#[test]
fn decision_maintenance_never_writes_when_nothing_is_due_and_honors_shutdown() {
    let home = tempfile::tempdir_in("/tmp").unwrap();
    let daemon = home.path().join("daemon");
    std::fs::create_dir_all(&daemon).unwrap();
    let decisions = Arc::new(UserDecisionStore::new(daemon.clone()));
    let store_path = decisions.path();
    let shutdown = Arc::new(ShutdownRequest::new());
    let stopper = Arc::clone(&shutdown);

    let handle = spawn_decision_maintenance(
        decisions,
        empty_agent_runtime(DispatchStore::new(&daemon)),
        AdmissionGate::new(DaemonGeneration::new(), GenerationRole::Active),
        shutdown,
        Duration::from_millis(1),
    )
    .unwrap();
    // Let several ticks run, then stop: the worker must observe the request
    // rather than needing its tick to be short.
    std::thread::sleep(Duration::from_millis(30));
    stopper.request();
    handle.join().unwrap();

    // An idle tick decides "nothing is due" from a lock-free read, so it must
    // not have created the durable document at all — no fsync, no store lock.
    assert!(
        !store_path.exists(),
        "an idle maintenance tick must not write the decision store"
    );
    assert!(
        !daemon
            .join(usagi_core::infrastructure::persistence::store_lock::LOCK_FILE_NAME)
            .exists(),
        "an idle maintenance tick must not take the store lock"
    );
}

#[test]
fn decision_maintenance_stops_at_an_already_requested_shutdown() {
    let home = tempfile::tempdir_in("/tmp").unwrap();
    let daemon = home.path().join("daemon");
    std::fs::create_dir_all(&daemon).unwrap();
    let shutdown = Arc::new(ShutdownRequest::new());
    shutdown.request();
    spawn_decision_maintenance(
        Arc::new(UserDecisionStore::new(&daemon)),
        empty_agent_runtime(DispatchStore::new(&daemon)),
        AdmissionGate::new(DaemonGeneration::new(), GenerationRole::Active),
        shutdown,
        Duration::from_secs(30),
    )
    .unwrap()
    .join()
    .unwrap();
}

#[test]
fn the_retention_collector_ticks_until_shutdown_and_stops_when_already_down() {
    let shutdown = Arc::new(ShutdownRequest::new());
    let calls = Arc::new(AtomicUsize::new(0));
    let ticking = Arc::clone(&calls);
    let stopper = Arc::clone(&shutdown);
    let handle = spawn_retention_gc_worker(
        move || {
            if ticking.fetch_add(1, Ordering::AcqRel) >= 1 {
                stopper.request();
            }
        },
        Arc::clone(&shutdown),
        Duration::from_millis(1),
    )
    .unwrap();
    handle.join().unwrap();
    assert_eq!(calls.load(Ordering::Acquire), 2);

    // A daemon already shutting down never collects.
    let cancelled = Arc::new(ShutdownRequest::new());
    cancelled.request();
    let skipped = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&skipped);
    let handle = spawn_retention_gc_worker(
        move || {
            counter.fetch_add(1, Ordering::AcqRel);
        },
        cancelled,
        Duration::from_millis(1),
    )
    .unwrap();
    handle.join().unwrap();
    assert_eq!(skipped.load(Ordering::Acquire), 0);
}

#[test]
fn a_panicked_background_worker_reports_danger_and_requests_shutdown() {
    use usagi_core::infrastructure::ipc::MetricsAction;
    use usagi_tui::usecase::application::daemon_health::{
        DaemonHealth, DaemonHealthTracker, HealthReason,
    };

    let shutdown = Arc::new(ShutdownRequest::new());
    let handle = spawn_retention_gc_worker(
        || panic!("injected retention worker panic"),
        Arc::clone(&shutdown),
        Duration::from_secs(30),
    )
    .unwrap();
    assert!(handle.join().is_err());
    assert!(shutdown.is_requested());

    let broker = Arc::new(Mutex::new(MetricsBroker::with_runtime_health(
        AgentConcurrencyGauge::default(),
        shutdown.background_worker_health(),
    )));
    let sampler = Arc::new(Mutex::new(ProcessResourceSampler { previous: None }));
    let pipeline = TerminalPipelineMetrics::default();
    let mut observer = None;
    let snapshot = metrics_response(
        &broker,
        &sampler,
        &pipeline,
        &mut observer,
        MetricsAction::Snapshot,
    );
    assert_eq!(snapshot.failed_background_workers, 1);

    let mut tracker = DaemonHealthTracker::default();
    tracker.observe(&snapshot);
    assert_eq!(
        tracker.evaluate(i64::try_from(snapshot.sampled_at_ms).unwrap()),
        DaemonHealth::Danger(HealthReason::BackgroundWorkerStopped)
    );
}

#[test]
fn every_critical_worker_unexpected_return_requests_shutdown_and_closes_its_source() {
    for worker in [
        BackgroundWorker::AgentObserver,
        BackgroundWorker::TerminalObserver,
        BackgroundWorker::PrProjection,
    ] {
        let shutdown = Arc::new(ShutdownRequest::new());
        let closed = Arc::new(AtomicBool::new(false));
        let observed = Arc::clone(&closed);
        let handle = spawn_critical_worker(
            "injected-critical-worker",
            worker,
            Arc::clone(&shutdown),
            move || observed.store(true, Ordering::Release),
            |_| {},
        )
        .unwrap();

        handle.join().unwrap();
        assert!(
            shutdown.is_requested(),
            "{worker:?} did not stop the daemon"
        );
        assert!(
            closed.load(Ordering::Acquire),
            "{worker:?} source stayed open"
        );
        assert_eq!(shutdown.background_worker_health().failed_count(), 1);
    }
}

#[test]
fn every_critical_worker_panic_is_recorded_before_unwind_and_requests_shutdown() {
    for worker in [
        BackgroundWorker::AgentObserver,
        BackgroundWorker::TerminalObserver,
        BackgroundWorker::PrProjection,
    ] {
        let shutdown = Arc::new(ShutdownRequest::new());
        let closed = Arc::new(AtomicBool::new(false));
        let observed = Arc::clone(&closed);
        let handle = spawn_critical_worker(
            "injected-critical-worker",
            worker,
            Arc::clone(&shutdown),
            move || observed.store(true, Ordering::Release),
            move |_| panic!("injected {worker:?} panic"),
        )
        .unwrap();

        assert!(handle.join().is_err());
        assert!(
            shutdown.is_requested(),
            "{worker:?} did not stop the daemon"
        );
        assert!(
            closed.load(Ordering::Acquire),
            "{worker:?} source stayed open"
        );
        assert_eq!(shutdown.background_worker_health().failed_count(), 1);
    }
}

#[test]
fn standby_client_panic_reaches_only_the_process_shutdown_domain() {
    let process = Arc::new(ShutdownRequest::new());
    let shutdown = StandbyShutdownDomains::new(Arc::clone(&process));
    let panic = panic::catch_unwind(AssertUnwindSafe({
        let shutdown = shutdown.clone();
        move || {
            let _guard = shutdown.process_panic_guard();
            panic!("injected standby client panic");
        }
    }));
    assert!(panic.is_err());
    assert!(process.is_requested());
    assert!(!shutdown.replacement.is_requested());
}

#[test]
fn a_clean_panic_guard_does_not_request_shutdown() {
    let completed = Arc::new(ShutdownRequest::new());
    {
        let _guard = ShutdownOnWorkerPanic {
            shutdown: Arc::clone(&completed),
        };
    }
    assert!(!completed.is_requested());
}

#[test]
fn standby_accept_exit_distinguishes_promotion_from_failure() {
    let unavailable_process = Arc::new(ShutdownRequest::new());
    let unavailable = StandbyShutdownDomains::new(Arc::clone(&unavailable_process));
    let error = unavailable
        .accept_lifetime(|_| Err(std::io::Error::other("injected wake failure")))
        .err()
        .unwrap();
    assert_eq!(error.kind(), std::io::ErrorKind::Other);
    assert!(unavailable_process.is_requested());
    assert!(!unavailable.replacement.is_requested());

    let unexpected_process = Arc::new(ShutdownRequest::new());
    let unexpected = StandbyShutdownDomains::new(Arc::clone(&unexpected_process));
    {
        let mut lifetime = unexpected.accept_lifetime(ShutdownPipe::mirroring).unwrap();
        // The production loop reaches the same completion call after a poll
        // error, but an absent replacement request must keep it unexpected.
        lifetime.finish_planned();
    }
    assert!(unexpected_process.is_requested());

    let promoted_process = Arc::new(ShutdownRequest::new());
    let promoted = StandbyShutdownDomains::new(Arc::clone(&promoted_process));
    {
        let mut lifetime = promoted.accept_lifetime(ShutdownPipe::mirroring).unwrap();
        promoted.request_replacement();
        assert!(!lifetime.wake.wait_for_listener(-1));
        lifetime.finish_planned();
    }
    assert!(promoted.replacement.is_requested());
    assert!(!promoted_process.is_requested());
}

#[test]
fn an_unfinished_pty_watcher_requests_shutdown() {
    let shutdown = Arc::new(ShutdownRequest::new());
    {
        let _lifecycle = ShutdownOnUnexpectedWorkerExit::new(Arc::clone(&shutdown));
    }
    assert!(shutdown.is_requested());
}

#[test]
fn planned_critical_worker_shutdown_joins_without_a_health_failure() {
    let shutdown = Arc::new(ShutdownRequest::new());
    let handle = spawn_critical_worker(
        "planned-critical-worker",
        BackgroundWorker::AgentObserver,
        Arc::clone(&shutdown),
        || panic!("planned shutdown must not run failure cleanup"),
        ShutdownRequest::wait_until_requested,
    )
    .unwrap();

    shutdown.request();
    handle.join().unwrap();
    assert_eq!(shutdown.background_worker_health().failed_count(), 0);
}

#[test]
fn lifecycle_owner_closes_sources_and_joins_every_critical_worker() {
    let shutdown = Arc::new(ShutdownRequest::new());
    let health = shutdown.background_worker_health();
    let projection = Arc::new(PrProjectionQueue::new());
    let joined = Arc::new(AtomicUsize::new(0));
    let mut workers = DaemonBackgroundWorkers::new(shutdown, Arc::clone(&projection));

    for worker in [
        BackgroundWorker::AgentObserver,
        BackgroundWorker::TerminalObserver,
        BackgroundWorker::PrProjection,
    ] {
        let completed = Arc::clone(&joined);
        workers.push(
            spawn_critical_worker(
                "planned-critical-worker",
                worker,
                Arc::clone(&workers.shutdown),
                || panic!("planned shutdown must not run failure cleanup"),
                move |shutdown| {
                    shutdown.wait_until_requested();
                    completed.fetch_add(1, Ordering::AcqRel);
                },
            )
            .unwrap(),
        );
    }

    drop(workers);
    assert_eq!(joined.load(Ordering::Acquire), 3);
    assert_eq!(health.failed_count(), 0);
    assert_eq!(projection.recv(), None);
}

#[test]
fn the_draining_collector_retries_observations_and_never_outlives_shutdown() {
    let shutdown = Arc::new(ShutdownRequest::new());
    let calls = Arc::new(AtomicUsize::new(0));
    let observed = Arc::clone(&calls);
    let handle = spawn_draining_collection_worker(
        move || observed.fetch_add(1, Ordering::AcqRel) >= 1,
        Arc::clone(&shutdown),
        Duration::from_millis(1),
    )
    .unwrap();
    handle.join().unwrap();
    assert_eq!(calls.load(Ordering::Acquire), 2);
    assert!(shutdown.is_requested());

    // Tests do not leave the product worker parked on a fixed sleep: an
    // already-observed shutdown makes it return without another collection
    // observation, and the handle is always joined.
    let skipped = Arc::new(AtomicUsize::new(0));
    let counter = Arc::clone(&skipped);
    let handle = spawn_draining_collection_worker(
        move || {
            counter.fetch_add(1, Ordering::AcqRel);
            false
        },
        shutdown,
        Duration::from_secs(30),
    )
    .unwrap();
    handle.join().unwrap();
    assert_eq!(skipped.load(Ordering::Acquire), 0);
}

fn session_test_hello() -> usagi_core::infrastructure::ipc::ServerHello {
    use usagi_core::infrastructure::ipc::{
        BuildIdentity, ConnectionId, DaemonGeneration, GenerationRole, ProtocolLimits,
        ProtocolVersion,
    };
    usagi_core::infrastructure::ipc::ServerHello {
        connection_nonce: "test".into(),
        connection_id: ConnectionId("connection".into()),
        daemon_generation: DaemonGeneration("generation".into()),
        generation_role: GenerationRole::Active,
        protocol: ProtocolVersion {
            generation: 1,
            revision: 0,
        },
        capabilities: vec![],
        build: BuildIdentity {
            version: "test".into(),
            commit: "test".into(),
            target: "test".into(),
            artifact: "test-artifact".into(),
        },
        limits: ProtocolLimits::default(),
        daemon_process: None,
    }
}

fn metrics_response(
    broker: &SharedMetricsBroker,
    sampler: &SharedProcessResourceSampler,
    pipeline: &TerminalPipelineMetrics,
    observer: &mut Option<MetricsObserver>,
    action: usagi_core::infrastructure::ipc::MetricsAction,
) -> usagi_core::infrastructure::ipc::DaemonMetrics {
    use usagi_core::infrastructure::ipc::DaemonRequest;
    use usagi_core::infrastructure::ipc::{EnvelopeKind, ResponseOutcome};

    let response = dispatch_metrics(
        broker,
        sampler,
        pipeline,
        observer,
        usagi_core::infrastructure::ipc::RequestId("metrics".into()),
        &DaemonRequest::Metrics { action },
        &session_test_hello(),
    );
    let EnvelopeKind::Response { outcome, body, .. } = response.kind else {
        panic!("metrics dispatch must produce a response")
    };
    assert_eq!(outcome, ResponseOutcome::Ok);
    serde_json::from_value(body).unwrap()
}

#[test]
fn production_snapshot_polling_does_not_drop_but_a_slow_observer_does() {
    use usagi_core::infrastructure::ipc::MetricsAction;

    let broker = Arc::new(Mutex::new(MetricsBroker::default()));
    let sampler = Arc::new(Mutex::new(ProcessResourceSampler { previous: None }));
    let pipeline = TerminalPipelineMetrics::default();
    let mut snapshot_client = None;
    for _ in 0..4 {
        let snapshot = metrics_response(
            &broker,
            &sampler,
            &pipeline,
            &mut snapshot_client,
            MetricsAction::Snapshot,
        );
        assert_eq!(snapshot.active_subscribers, 0);
        assert_eq!(snapshot.dropped_updates, 0);
    }

    let mut slow = None;
    assert_eq!(
        metrics_response(
            &broker,
            &sampler,
            &pipeline,
            &mut slow,
            MetricsAction::Subscribe,
        )
        .active_subscribers,
        1
    );
    metrics_response(
        &broker,
        &sampler,
        &pipeline,
        &mut snapshot_client,
        MetricsAction::Snapshot,
    );
    let dropped = metrics_response(
        &broker,
        &sampler,
        &pipeline,
        &mut snapshot_client,
        MetricsAction::Snapshot,
    );
    assert_eq!(dropped.dropped_updates, 1);

    let disconnected = slow.take().unwrap();
    broker
        .lock()
        .unwrap()
        .unsubscribe(disconnected.subscription());
    assert_eq!(broker.lock().unwrap().snapshot().active_subscribers, 0);

    let restarted = Arc::new(Mutex::new(MetricsBroker::default()));
    let restarted_sampler = Arc::new(Mutex::new(ProcessResourceSampler { previous: None }));
    let restarted_snapshot = metrics_response(
        &restarted,
        &restarted_sampler,
        &pipeline,
        &mut snapshot_client,
        MetricsAction::Snapshot,
    );
    assert_eq!(restarted_snapshot.active_subscribers, 0);
    assert_eq!(restarted_snapshot.dropped_updates, 0);
}

/// The metrics reply carries the Agent concurrency the daemon's own admission
/// authority published, and it reads that level **without** the Agent runtime
/// lock: a display-only tick may never wait behind a launch (#644).
#[test]
fn production_metrics_report_agent_concurrency_without_taking_the_agent_lock() {
    use usagi_core::infrastructure::ipc::{AgentConcurrency, MetricsAction};

    let gauge = AgentConcurrencyGauge::default();
    let broker = Arc::new(Mutex::new(MetricsBroker::with_agent_concurrency(
        gauge.clone(),
    )));
    let sampler = Arc::new(Mutex::new(ProcessResourceSampler { previous: None }));
    let pipeline = TerminalPipelineMetrics::default();
    let mut client = None;

    // Before any authority publishes, the reply says "unknown" rather than an
    // idle zero, and it declares the schema that carries the projection.
    let unknown = metrics_response(
        &broker,
        &sampler,
        &pipeline,
        &mut client,
        MetricsAction::Subscribe,
    );
    assert_eq!(unknown.agent_concurrency, None);
    assert_eq!(unknown.schema_version, 5);

    // What the authority publishes is what the reply reports, on the very next
    // request and without another sample being pushed.
    gauge.publish(2, AGENT_RUNTIME_LIMIT);
    let reported = metrics_response(
        &broker,
        &sampler,
        &pipeline,
        &mut client,
        MetricsAction::Snapshot,
    );
    assert_eq!(
        reported.agent_concurrency,
        Some(AgentConcurrency {
            in_use: 2,
            limit: u32::try_from(AGENT_RUNTIME_LIMIT).unwrap(),
        })
    );

    // The reply is produced while another thread holds the Agent runtime's
    // authority. `dispatch_metrics` has no access to that runtime by
    // construction; this bounds the regression that would give it one, so a
    // launch could no longer stall the mascot's metrics tick.
    let authority = Arc::new(Mutex::new(()));
    let held = Arc::clone(&authority);
    let (holding, holds) = mpsc::channel();
    let (release, released) = mpsc::channel();
    let holder = std::thread::spawn(move || {
        let guard = held.lock().expect("fresh mutex");
        holding.send(()).expect("the test waits for the held lock");
        released.recv().expect("the test releases the lock");
        drop(guard);
    });
    holds.recv().expect("the authority is held");
    let (answered, answer) = mpsc::channel();
    let replying = std::thread::spawn(move || {
        let mut isolated = None;
        let reply = metrics_response(
            &broker,
            &sampler,
            &TerminalPipelineMetrics::default(),
            &mut isolated,
            MetricsAction::Snapshot,
        );
        let _ = answered.send(reply);
    });
    let reply = answer
        .recv_timeout(Duration::from_secs(10))
        .expect("a metrics reply never waits on the Agent authority");
    assert_eq!(
        reply.agent_concurrency,
        Some(AgentConcurrency {
            in_use: 2,
            limit: u32::try_from(AGENT_RUNTIME_LIMIT).unwrap(),
        })
    );
    replying.join().expect("the reply thread finished");
    release.send(()).expect("the holder is still waiting");
    holder.join().expect("the holder released the authority");
}

#[test]
fn failed_create_and_remove_replay_as_error_envelopes_without_success_hooks() {
    use usagi_core::infrastructure::ipc::SessionAction;
    use usagi_core::infrastructure::ipc::{EnvelopeKind, ErrorCode, ResponseOutcome};

    for action in [SessionAction::Create, SessionAction::Remove] {
        let response = session_response_envelope(
            action,
            Err(SessionRuntimeError::DurableFailure(
                "durable session failure".into(),
            )),
            usagi_core::infrastructure::ipc::RequestId("request".into()),
            &session_test_hello(),
        );
        let EnvelopeKind::Response { outcome, body, .. } = response.kind else {
            panic!("session dispatch must produce a response")
        };
        assert_eq!(body, serde_json::Value::Null);
        let ResponseOutcome::Error(error) = outcome else {
            panic!("failed session replay must not be accepted")
        };
        assert_eq!(error.code, ErrorCode::InvalidArgument);
        assert_eq!(error.message, "durable session failure");
        assert!(body.get("hook").is_none());
    }
}

#[test]
fn session_response_envelope_covers_every_ok_outcome_variant() {
    use usagi_core::infrastructure::ipc::{
        EnvelopeKind, OperationId, RequestId, ResponseOutcome, SessionAction,
    };
    use usagi_daemon::usecase::session_runtime::SessionReply;

    let hello = session_test_hello();
    let req = || RequestId("req".into());

    // Create / Remove attach Accepted + lifecycle hook when body is an object.
    for (action, expected_kind) in [
        (SessionAction::Create, "session.created"),
        (SessionAction::Remove, "session.removed"),
    ] {
        let reply = SessionReply {
            operation_id: "op-1".into(),
            revision: 7,
            body: serde_json::json!({"ok": true}),
        };
        let EnvelopeKind::Response { outcome, body, .. } =
            session_response_envelope(action, Ok(reply), req(), &hello).kind
        else {
            panic!("expected Response");
        };
        assert_eq!(
            outcome,
            ResponseOutcome::Accepted {
                operation_id: OperationId("op-1".into()),
                operation_revision: 7,
            }
        );
        assert_eq!(body["hook"]["kind"], expected_kind);
        assert_eq!(body["hook"]["operation_id"], "op-1");
        assert_eq!(body["hook"]["revision"], 7);
    }

    // Non-object Create body skips hook insertion cleanly; non-mutating List returns Ok.
    let non_obj = SessionReply {
        operation_id: "op-2".into(),
        revision: 2,
        body: serde_json::json!(null),
    };
    let EnvelopeKind::Response { body, .. } =
        session_response_envelope(SessionAction::Create, Ok(non_obj), req(), &hello).kind
    else {
        panic!("expected Response");
    };
    assert_eq!(body, serde_json::Value::Null);

    let list_reply = SessionReply {
        operation_id: "op-3".into(),
        revision: 3,
        body: serde_json::json!({"sessions": []}),
    };
    let EnvelopeKind::Response { outcome, body, .. } =
        session_response_envelope(SessionAction::List, Ok(list_reply), req(), &hello).kind
    else {
        panic!("expected Response");
    };
    assert_eq!(outcome, ResponseOutcome::Ok);
    assert!(body.get("hook").is_none());
}

#[test]
fn session_response_envelope_covers_every_error_variant() {
    use usagi_core::infrastructure::ipc::{
        EnvelopeKind, ErrorCode, RequestId, ResponseOutcome, SessionAction, SideEffect,
    };
    use usagi_daemon::usecase::session_runtime::{DelegationFailure, DelegationReconcile};

    let hello = session_test_hello();
    let req = || RequestId("req".into());

    // Delegation failure maps both left_side_effect() branches.
    for (reconcile, expected_side_effect) in [
        (DelegationReconcile::Compensated, SideEffect::None),
        (
            DelegationReconcile::CompensationFailed,
            SideEffect::PartialOrUnknown,
        ),
    ] {
        let EnvelopeKind::Response { outcome, .. } = session_response_envelope(
            SessionAction::DelegateBrief,
            Err(SessionRuntimeError::Delegation(DelegationFailure {
                code: ErrorCode::Unavailable,
                message: "delegation failed".into(),
                session_id: SessionId::new(),
                run_operation_id: "run-1".into(),
                reconcile,
            })),
            req(),
            &hello,
        )
        .kind
        else {
            panic!("expected Response");
        };
        let ResponseOutcome::Error(error) = outcome else {
            panic!("expected Error");
        };
        assert_eq!(error.code, ErrorCode::Unavailable);
        assert_eq!(error.message, "delegation failed");
        assert_eq!(error.side_effect, expected_side_effect);
        assert!(error.details.is_some());
    }

    // Non-delegation error variants map to their protocol error codes and safe messages.
    for (error, expected_code) in [
        (
            SessionRuntimeError::IdempotencyConflict,
            ErrorCode::IdempotencyConflict,
        ),
        (
            SessionRuntimeError::AgentFailure {
                code: ErrorCode::StaleTarget,
                message: "busy".into(),
            },
            ErrorCode::StaleTarget,
        ),
        (
            SessionRuntimeError::Delivery("offline".into()),
            ErrorCode::Unavailable,
        ),
        (
            SessionRuntimeError::PermissionDenied,
            ErrorCode::PermissionDenied,
        ),
        (
            SessionRuntimeError::UnknownSession,
            ErrorCode::InvalidArgument,
        ),
    ] {
        let expected_message = error.safe_message();
        let EnvelopeKind::Response { outcome, .. } =
            session_response_envelope(SessionAction::List, Err(error), req(), &hello).kind
        else {
            panic!("expected Response");
        };
        let ResponseOutcome::Error(proto_error) = outcome else {
            panic!("expected Error");
        };
        assert_eq!(proto_error.code, expected_code);
        assert_eq!(proto_error.message, expected_message);
    }
}

#[test]
fn only_an_exact_merged_pr_head_authorizes_squash_branch_deletion() {
    use usagi_core::domain::pr_inventory::{PrInventory, PrState, canonicalize};

    let session = SessionId::new();
    let identity = canonicalize("https://github.com/o/r/pull/1").unwrap();
    let head = "a".repeat(40);
    let mut inventory = PrInventory::default();
    inventory.discover([identity.clone()]);
    inventory.entries.get_mut(&identity).unwrap().state = PrState::Merged;
    inventory.entries.get_mut(&identity).unwrap().head_oid = Some(head.clone());
    let snapshot = usagi_core::infrastructure::ipc::PrSnapshot::from((session, inventory.clone()));
    assert_eq!(
        exact_merged_pr_head(Some(snapshot), Some(head.clone())),
        Some(head.clone())
    );

    inventory.entries.get_mut(&identity).unwrap().state = PrState::Open;
    assert_eq!(
        exact_merged_pr_head(
            Some(usagi_core::infrastructure::ipc::PrSnapshot::from((
                session,
                inventory.clone()
            ))),
            Some(head.clone())
        ),
        None
    );
    inventory.entries.get_mut(&identity).unwrap().state = PrState::Merged;
    assert_eq!(
        exact_merged_pr_head(
            Some(usagi_core::infrastructure::ipc::PrSnapshot::from((
                session, inventory
            ))),
            Some("b".repeat(40))
        ),
        None
    );
    assert_eq!(
        exact_merged_pr_head(
            Some(usagi_core::infrastructure::ipc::PrSnapshot::from((
                session,
                PrInventory::default()
            ))),
            None
        ),
        None
    );
    assert_eq!(exact_merged_pr_head(None, Some(head)), None);
}

#[test]
fn each_repository_head_of_a_multi_repo_session_is_proven_on_its_own() {
    use usagi_core::domain::pr_inventory::{PrInventory, PrState, canonicalize};
    use usagi_core::domain::session_lifecycle::join_merged_heads;

    let session = SessionId::new();
    let (merged, open, unknown) = ("a".repeat(40), "b".repeat(40), "c".repeat(40));
    let mut inventory = PrInventory::default();
    for (url, state, head) in [
        ("https://github.com/o/core/pull/1", PrState::Merged, &merged),
        ("https://github.com/o/infra/pull/2", PrState::Open, &open),
    ] {
        let identity = canonicalize(url).unwrap();
        inventory.discover([identity.clone()]);
        let entry = inventory.entries.get_mut(&identity).unwrap();
        entry.state = state;
        entry.head_oid = Some(head.clone());
    }
    let snapshot = usagi_core::infrastructure::ipc::PrSnapshot::from((session, inventory));
    // Only the merged repository's head survives: the others keep `branch -d`.
    assert_eq!(
        exact_merged_pr_head(
            Some(snapshot.clone()),
            join_merged_heads([open.as_str(), merged.as_str(), unknown.as_str()])
        ),
        Some(merged)
    );
    assert_eq!(
        exact_merged_pr_head(
            Some(snapshot),
            join_merged_heads([open.as_str(), unknown.as_str()])
        ),
        None
    );
}

#[test]
fn unavailable_pr_inventory_falls_back_to_safe_branch_deletion() {
    let directory = tempfile::tempdir().unwrap();
    std::fs::write(directory.path().join("pr-inventory.json"), "not json").unwrap();
    let inventory = Arc::new(Mutex::new(OutputPrProjector::new(FencedPrInventory::new(
        PrInventoryStore::new(directory.path()),
        GenerationRole::Active,
    ))));

    assert_eq!(
        best_effort_merged_pr_head(&inventory, SessionId::new(), Some("a".repeat(40))),
        None
    );
}

#[test]
fn product_mcp_arguments_start_usagi_mcp_from_the_daemon_binary() {
    let command = Path::new("/opt/usagi/bin/usagi");

    let codex = codex_integration_arguments(command, Some([0, 150, 0])).unwrap();
    assert_eq!(
        &codex[..12],
        [
            "-c",
            "mcp_servers.usagi.command = \"/opt/usagi/bin/usagi\"",
            "-c",
            "mcp_servers.usagi.args = [\"mcp\"]",
            "-c",
            "mcp_servers.usagi.env_vars = [\"USAGI_HOME\", \"USAGI_RUNTIME_MODE\", \"USAGI_WORKSPACE_ROOT\", \"USAGI_TRUST_ROOT\"]",
            "-c",
            "mcp_servers.usagi.required = true",
            "-c",
            "mcp_servers.usagi.default_tools_approval_mode = \"approve\"",
            "-c",
            "features.hooks = true",
        ]
    );
    assert_eq!(codex.len(), 26);
    assert_eq!(
        codex_integration_arguments(command, None).unwrap().len(),
        24
    );
    for (event, phase) in AGENT_PHASE_HOOK_EVENTS {
        if matches!(event, "Notification" | "PermissionRequest" | "StopFailure") {
            assert!(
                !codex
                    .iter()
                    .any(|argument| argument.starts_with(&format!("hooks.{event}")))
            );
            continue;
        }
        let assignment = codex
            .iter()
            .find(|argument| argument.starts_with(&format!("hooks.{event} = ")))
            .unwrap_or_else(|| panic!("missing Codex {event} hook"));
        assert!(
            assignment.contains(&format!("agent-phase {}", phase.as_token())),
            "{assignment}"
        );
    }
    let session_start = codex
        .iter()
        .find(|argument| argument.starts_with("hooks.SessionStart = "))
        .unwrap();
    assert!(session_start.contains("agent-phase ready"));
    assert!(!session_start.contains("matcher"));
    assert!(!session_start.contains("codex-session-capture"));
    let session_end = codex
        .iter()
        .find(|argument| argument.starts_with("hooks.SessionEnd = "))
        .unwrap();
    assert!(session_end.contains("timeout = 3"));
    assert_eq!(
        claude_mcp_arguments(command).unwrap(),
        [
            "--mcp-config",
            r#"{"mcpServers":{"usagi":{"args":["mcp"],"command":"/opt/usagi/bin/usagi"}}}"#,
            "--allowedTools",
            "mcp__usagi",
        ]
    );
}

#[cfg(unix)]
/// The scheduled smoke reads this fixture via `cargo test -- --show-output`.
/// The production builders get only synthetic, non-sensitive values.
#[test]
fn codex_cli_compatibility_fixture() {
    let mut overrides =
        codex_integration_arguments(Path::new("/fixture/usagi"), Some([0, 175, 0])).unwrap();
    overrides.extend(codex_developer_instructions_arguments("fixture role"));
    let role = (
        usagi_core::domain::role::RoleId::new("reviewer").unwrap(),
        String::new(),
        toml::from_str("codex = 'medium'").unwrap(),
    );
    overrides.extend(agent_provisioning::role_effort_arguments(
        DefaultModel::OpenAi,
        Some(&role),
        &provision_context(None),
    ));
    overrides.extend([
        "-c".into(),
        usagi_daemon::usecase::codex::ROOT_HEADLESS_POLICY.into(),
    ]);
    let (pairs, remainder) = overrides.as_chunks::<2>();
    assert_eq!(remainder, [] as [String; 0]);
    for [option, value] in pairs {
        assert_eq!(option, "-c");
        value.parse::<toml::Table>().unwrap();
    }
    println!(
        "USAGI_OVERRIDES={}",
        serde_json::to_string(&overrides).unwrap()
    );
}

#[test]
fn codex_headless_role_effort_keeps_the_saved_model_or_inherits_both() {
    use agent_provisioning::role_effort_arguments;
    use usagi_core::domain::agent::{LaunchMode, ModelSelector};
    let mut context = provision_context(None);
    context.mode = LaunchMode::Headless;
    context.resume = true;
    let role = (
        usagi_core::domain::role::RoleId::new("reviewer").unwrap(),
        String::new(),
        toml::from_str("codex = 'high'").unwrap(),
    );
    assert_eq!(
        role_effort_arguments(DefaultModel::OpenAi, Some(&role), &context),
        [] as [String; 0]
    );
    context.model = Some(ModelSelector::new("gpt-5.5").unwrap());
    assert_eq!(
        role_effort_arguments(DefaultModel::OpenAi, Some(&role), &context),
        ["-c", r#"model_reasoning_effort="high""#, "-m", "gpt-5.5"]
    );
}

#[test]
fn role_effort_refreshes_on_resume_and_leaves_unconfigured_models_unchanged() {
    use agent_provisioning::{resolve_effective_role_from_catalog, role_effort_arguments};
    use usagi_core::domain::role::RoleScope;
    let data = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let path = data.path().join("roles.toml");
    let load = |level: &str| {
        std::fs::write(
            &path,
            format!(
                r#"
version = 1
[defaults]
root = "reviewer"
[roles.reviewer]
summary = "Reviewer"
scopes = ["root"]
instructions = "Review"
[roles.reviewer.effort]
claude = "{level}"
codex = {{ "gpt-5.5" = "xhigh" }}
agy = "medium"
"#
            ),
        )
        .unwrap();
        resolve_effective_role_from_catalog(data.path(), workspace.path(), None, RoleScope::Root)
            .unwrap()
            .unwrap()
    };
    let mut context = provision_context(None);
    let role = load("low");
    assert_eq!(
        role_effort_arguments(DefaultModel::Claude, None, &context),
        [] as [String; 0]
    );
    assert_eq!(
        role_effort_arguments(DefaultModel::Claude, Some(&role), &context),
        ["--effort", "low"]
    );
    assert_eq!(
        role_effort_arguments(DefaultModel::Agy, Some(&role), &context),
        ["--effort", "medium"]
    );
    assert_eq!(
        role_effort_arguments(DefaultModel::OpenAi, Some(&role), &context),
        [] as [String; 0]
    );
    context.model = Some(usagi_core::domain::agent::ModelSelector::new("gpt-5.5").unwrap());
    assert_eq!(
        role_effort_arguments(DefaultModel::OpenAi, Some(&role), &context),
        ["-c", r#"model_reasoning_effort="xhigh""#]
    );
    context.resume = true;
    let updated = load("high");
    assert_eq!(updated.0, role.0);
    assert_eq!(
        role_effort_arguments(DefaultModel::Claude, Some(&updated), &context),
        ["--effort", "high"]
    );
}

#[test]
fn rendered_codex_hook_toml_parses_and_executes_every_wired_command() {
    use std::os::unix::fs::PermissionsExt as _;

    let fixture = tempfile::tempdir().unwrap();
    let bin = fixture.path().join("hook bin");
    std::fs::create_dir(&bin).unwrap();
    let command = bin.join("usagi'fixture");
    let log = fixture.path().join("hook.log");
    std::fs::write(
        &command,
        "#!/bin/sh\npayload=$(cat)\nprintf '%s|%s\\n' \"$*\" \"$payload\" >> \"$USAGI_HOOK_TEST_LOG\"\n",
    )
    .unwrap();
    std::fs::set_permissions(&command, std::fs::Permissions::from_mode(0o700)).unwrap();

    let arguments = codex_integration_arguments(&command, Some([0, 150, 0])).unwrap();
    let (pairs, remainder) = arguments.as_chunks::<2>();
    assert_eq!(remainder, [] as [String; 0]);
    let assignments = pairs
        .iter()
        .filter_map(|pair| pair[1].strip_prefix("hooks.").map(str::to_owned))
        .collect::<Vec<_>>();
    assert_eq!(assignments.len(), 7);

    for assignment in assignments {
        let (event_and_key, groups) = assignment.split_once(" = ").unwrap();
        let event = event_and_key.trim();
        let document = toml::from_str::<toml::Value>(&format!("value = {groups}"))
            .unwrap_or_else(|error| panic!("invalid generated {event} TOML: {error}"));
        let groups = document["value"]
            .as_array()
            .expect("hook groups are an array");
        for group in groups {
            let hooks = group["hooks"].as_array().expect("group hooks are an array");
            for hook in hooks {
                let rendered = hook["command"].as_str().expect("command hook");
                let mut child = Command::new("/bin/sh")
                    .args(["-c", rendered])
                    .env("USAGI_HOOK_TEST_LOG", &log)
                    .stdin(std::process::Stdio::piped())
                    .spawn()
                    .unwrap();
                write!(
                    child.stdin.take().unwrap(),
                    "{{\"hook_event_name\":\"{event}\",\"source\":\"startup\",\"session_id\":\"fixture-session\"}}"
                )
                .unwrap();
                assert!(child.wait().unwrap().success(), "{event}: {rendered}");
            }
        }
    }

    let calls = std::fs::read_to_string(log).unwrap();
    for expected in [
        "agent-phase ready|",
        "agent-phase running|",
        "agent-phase paused|",
        "agent-phase ended|",
        "agent-phase exited|",
    ] {
        assert!(calls.contains(expected), "missing {expected}: {calls}");
    }
    assert_eq!(calls.lines().count(), 7, "{calls}");
}

#[test]
fn removed_local_llm_setting_is_ignored_before_daemon_provisioning() {
    let base = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    // Production selects the base itself, so its settings file is the base's.
    let data_home = paths::DataHome::new(base.path(), paths::RuntimeMode::Production);
    let storage = Storage::new(data_home.selected());
    let tools = configured_mcp_tools(&data_home.selected(), workspace.path()).unwrap();
    assert_eq!(tools.families, McpToolFamilies { memory: true });

    std::fs::create_dir_all(storage.dir()).unwrap();
    std::fs::write(
        storage.dir().join("settings.json"),
        r#"{"local_llm":{"enabled":true,"model":"qwen2.5-coder:7b"}}"#,
    )
    .unwrap();
    let tools = configured_mcp_tools(&data_home.selected(), workspace.path()).unwrap();
    assert_eq!(tools.families, McpToolFamilies { memory: true });
}

#[test]
fn tool_families_follow_the_registered_workspace_and_fail_closed_when_unreadable() {
    use usagi_core::domain::settings::LocalSettings;

    let base = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let data_home = paths::DataHome::new(base.path(), paths::RuntimeMode::Production);
    let store = WorkspaceSettingsStore::new(workspace.path());

    // The workspace layer decides, exactly as it does for `usagi mcp`.
    store
        .save(&LocalSettings {
            memory_enabled: Some(false),
            ..LocalSettings::default()
        })
        .unwrap();
    assert_eq!(
        configured_mcp_tools(&data_home.selected(), workspace.path())
            .unwrap()
            .families,
        McpToolFamilies { memory: false }
    );

    // A prompt that advertised tools the MCP server cannot register would be
    // worse than no launch, so an unreadable layer fails the provision.
    std::fs::write(store.path(), "{ not json").unwrap();
    assert!(configured_mcp_tools(&data_home.selected(), workspace.path()).is_err());
}

#[test]
fn system_prompt_arguments_follow_scope_once_and_stay_parseable() {
    use usagi_core::domain::agent::prompt::{launch_system_prompt, scope_prompt};

    for mode in [SandboxMode::Root, SandboxMode::Session] {
        let expected = scope_prompt(prompt_scope(mode));
        let claude = claude_system_prompt_arguments(mode, None, None);
        assert_eq!(claude, ["--append-system-prompt", expected]);
        assert_eq!(
            claude
                .iter()
                .filter(|argument| argument.as_str() == "--append-system-prompt")
                .count(),
            1
        );

        let codex = codex_system_prompt_arguments(mode, None, None);
        assert_eq!(codex[0], "-c");
        assert_eq!(
            codex
                .iter()
                .filter(|argument| argument.starts_with("developer_instructions="))
                .count(),
            1
        );
        let parsed: toml::Value = toml::from_str(&codex[1]).unwrap();
        assert_eq!(parsed["developer_instructions"].as_str(), Some(expected));
    }

    // A later resolve (including a resume replacement) regenerates from
    // its current scope instead of retaining the previous provision.
    assert_ne!(
        claude_system_prompt_arguments(SandboxMode::Root, None, None),
        claude_system_prompt_arguments(SandboxMode::Session, None, None)
    );
    assert_ne!(
        codex_system_prompt_arguments(SandboxMode::Root, None, None),
        codex_system_prompt_arguments(SandboxMode::Session, None, None)
    );

    // The families the injected server registers reach both products through
    // the one composition, so neither adapter can describe a different set.
    let families = McpToolFamilies { memory: true };
    let expected = launch_system_prompt(PromptScope::Session, Some(families), None);
    assert_eq!(
        claude_system_prompt_arguments(SandboxMode::Session, Some(families), None),
        ["--append-system-prompt", &expected]
    );
    let codex = codex_system_prompt_arguments(SandboxMode::Session, Some(families), None);
    let parsed: toml::Value = toml::from_str(&codex[1]).unwrap();
    assert_eq!(
        parsed["developer_instructions"].as_str(),
        Some(expected.as_str())
    );
}

#[test]
fn role_instruction_is_injected_once_for_claude_and_codex_without_entering_user_prompt() {
    let role = usagi_core::domain::role::RoleId::new("reviewer").unwrap();
    let instructions = "Review correctness and tests.";
    let claude =
        claude_system_prompt_arguments(SandboxMode::Session, None, Some((&role, instructions)));
    assert_eq!(claude[0], "--append-system-prompt");
    assert_eq!(claude[1].matches("<role id=\"reviewer\">").count(), 1);
    assert_eq!(claude[1].matches(instructions).count(), 1);

    let codex =
        codex_system_prompt_arguments(SandboxMode::Session, None, Some((&role, instructions)));
    let parsed: toml::Value = toml::from_str(&codex[1]).unwrap();
    let prompt = parsed["developer_instructions"].as_str().unwrap();
    assert_eq!(prompt.matches("<role id=\"reviewer\">").count(), 1);
    assert_eq!(prompt.matches(instructions).count(), 1);
    assert!(!codex.iter().any(|argument| argument == instructions));
}

#[test]
fn root_role_definition_is_resolved_from_the_current_catalog_at_each_launch() {
    let temporary = tempfile::tempdir().unwrap();
    let workspace = temporary.path().join("workspace");
    let data = temporary.path().join("data");
    std::fs::create_dir_all(workspace.join(".usagi")).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    let data_home = paths::DataHome::new(&data, paths::RuntimeMode::Production);
    let sessions = open_session_runtime(
        workspace.clone(),
        &data.join("daemon"),
        &data,
        DaemonGeneration::new(),
    )
    .unwrap();
    let context = provision_context(None);
    let workspaces = one_workspace(
        &data.join("daemon"),
        &workspace,
        sessions,
        context.scope.workspace_id,
    );
    let catalog = |instructions: &str| {
        format!(
            r#"version = 1
[defaults]
root = "director"
[roles.director]
summary = "Direct"
scopes = ["root"]
instructions = "{instructions}"
"#
        )
    };

    std::fs::write(data.join("roles.toml"), catalog("first launch policy")).unwrap();
    let first = effective_role_instruction(&workspaces, &data_home, &workspace, &context)
        .unwrap()
        .unwrap();
    assert_eq!(first.0.as_str(), "director");
    assert_eq!(first.1, "first launch policy");

    std::fs::write(data.join("roles.toml"), catalog("next launch policy")).unwrap();
    let next = effective_role_instruction(&workspaces, &data_home, &workspace, &context)
        .unwrap()
        .unwrap();
    assert_eq!(next.1, "next launch policy");
}

#[test]
fn prompt_renderers_preserve_opaque_argv_and_escape_toml_controls() {
    let prompt = "don't reinterpret \"quotes\", C:\\work\nnext\tline\u{0000}\u{007f}";

    let claude = claude_prompt_arguments(prompt.to_owned());
    assert_eq!(claude, ["--append-system-prompt", prompt]);
    assert_eq!(claude.len(), 2);

    let codex = codex_developer_instructions_arguments(prompt);
    assert_eq!(codex[0], "-c");
    assert!(codex[1].contains(r#"\"quotes\""#));
    assert!(codex[1].contains(r"C:\\work\nnext\tline\u0000\u007F"));
    let parsed: toml::Value = toml::from_str(&codex[1]).unwrap();
    assert_eq!(parsed["developer_instructions"].as_str(), Some(prompt));
}

#[test]
fn pure_daemon_helpers_keep_their_decisions_measured() {
    assert!(matches!(transition_mode(false), TransitionMode::Planned));
    assert!(matches!(transition_mode(true), TransitionMode::Cold));

    let mut context = provision_context(None);
    assert_eq!(mcp_environment_allowlist(&context).len(), 4);
    context.inject_mcp = false;
    assert!(mcp_environment_allowlist(&context).is_empty());

    let text = "quote \" slash \\ backspace \u{0008} tab \t newline \n formfeed \u{000c} return \r null \u{0000}";
    let assignment = format!("value={}", toml_basic_string(text));
    let parsed: toml::Value = toml::from_str(&assignment).unwrap();
    assert_eq!(parsed["value"].as_str(), Some(text));

    let session = SessionId::new();
    let worktree = WorktreeId::new();
    let snapshot = serde_json::json!({
        "sessions": [{
            "session_id": session,
            "worktree_id": worktree,
            "lifecycle": "available"
        }]
    });
    assert_eq!(available_worktree(&snapshot, session), Some(worktree));
    assert_eq!(available_worktree(&snapshot, SessionId::new()), None);

    let payload = serde_json::json!({"value": "  present  ", "blank": " ", "number": 1});
    assert_eq!(
        dispatch::session::required_payload_string(&payload, "value").unwrap(),
        "present"
    );
    assert!(dispatch::session::required_payload_string(&payload, "missing").is_err());
    assert!(dispatch::session::required_payload_string(&payload, "blank").is_err());
    assert!(dispatch::session::required_payload_string(&payload, "number").is_err());

    for (mode, expected) in [
        (paths::RuntimeMode::Production, "production"),
        (paths::RuntimeMode::Development, "development"),
        (paths::RuntimeMode::Local, "local"),
    ] {
        assert_eq!(runtime_channel_for(mode), expected);
    }
    assert_eq!(
        runtime_channel(),
        runtime_channel_for(paths::runtime_mode())
    );
}

#[test]
fn integration_and_system_prompt_precede_resume_and_durable_prompt() {
    let mut codex_arguments =
        codex_integration_arguments(Path::new("/opt/usagi/bin/usagi"), None).unwrap();
    codex_arguments.extend(codex_system_prompt_arguments(
        SandboxMode::Session,
        None,
        None,
    ));
    codex_arguments.extend(["resume".to_owned(), "provider-session".to_owned()]);
    let codex = SpawnProvision::new([], codex_arguments);
    let (_, argv) = provisioned_agent_command(
        "codex",
        &["--".to_owned(), "user prompt".to_owned()],
        &codex,
    );
    let developer = argv
        .iter()
        .position(|argument| argument.starts_with("developer_instructions="))
        .unwrap();
    let resume = argv
        .iter()
        .position(|argument| argument == "resume")
        .unwrap();
    let separator = argv.iter().position(|argument| argument == "--").unwrap();
    assert!(developer < resume);
    assert!(resume < separator);
    assert_eq!(
        argv.iter()
            .filter(|argument| argument.starts_with("developer_instructions="))
            .count(),
        1
    );

    let prompt = usagi_core::domain::agent::prompt::scope_prompt(PromptScope::Session).to_owned();
    let mut claude = SpawnProvision::new(
        [],
        claude_system_prompt_arguments(SandboxMode::Session, None, None),
    );
    claude.set_sandbox_launcher(SandboxLauncher {
        program: "/opt/usagi/bin/usagi".to_owned(),
        prefix: vec!["claude-sandbox".to_owned(), "--".to_owned()],
    });
    claude.append_sensitive_arguments(["--resume".to_owned(), "provider-session".to_owned()]);
    let (program, argv) = provisioned_agent_command(
        "claude",
        &[
            "--model".to_owned(),
            "sonnet".to_owned(),
            "--".to_owned(),
            "user prompt".to_owned(),
        ],
        &claude,
    );
    assert_eq!(program, "/opt/usagi/bin/usagi");
    assert_eq!(
        argv,
        [
            "claude-sandbox",
            "--",
            "claude",
            "--append-system-prompt",
            prompt.as_str(),
            "--resume",
            "provider-session",
            "--model",
            "sonnet",
            "--",
            "user prompt",
        ]
    );
    assert_eq!(
        argv.iter()
            .filter(|argument| argument.as_str() == "--append-system-prompt")
            .count(),
        1
    );
}

#[test]
fn launch_environment_preparation_uses_no_agent_owner_and_requires_an_available_workspace() {
    use usagi_core::domain::settings::LocalSettings;
    use usagi_core::infrastructure::store::settings::WorkspaceSettingsStore;
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().join("workspace");
    std::fs::create_dir(&root).unwrap();
    let sessions = Arc::new(Mutex::new(
        SessionRuntime::open_at(
            root.clone(),
            FileSessionLifecycle::new(&temporary.path().join("sessions")),
            temporary.path(),
            DaemonGeneration::new(),
            AlwaysSuccessfulGit,
            PermissiveSessionWorktreeIo,
        )
        .unwrap(),
    ));
    let workspace = serde_json::from_value(
        sessions.lock().unwrap().snapshot().unwrap()["workspace_id"].clone(),
    )
    .unwrap();
    let workspaces = one_workspace(
        &temporary.path().join("tenants"),
        &root,
        sessions,
        workspace,
    );
    let environment = Arc::new(UserEnvironment::new(
        temporary.path().join("settings"),
        OpCli,
    ));
    WorkspaceSettingsStore::new(&root)
        .save(&LocalSettings {
            env: BTreeMap::from([("VALUE".into(), "prepared".into())]),
            ..LocalSettings::default()
        })
        .unwrap();
    let mut agent = empty_agent_runtime(DispatchStore::new(temporary.path().join("dispatch")));
    Arc::get_mut(&mut agent).unwrap().launch_environment =
        Some(super::agent::LaunchEnvironmentSource {
            environment: Arc::clone(&environment),
            workspaces,
        });
    let owner = agent.lock().unwrap();
    // A held owner cannot prevent settings preparation, and replay skips it.
    assert!(
        agent
            .prepare_environment(workspace, false)
            .unwrap()
            .is_none()
    );
    let preparation = agent.prepare_environment(workspace, true).unwrap().unwrap();
    assert_eq!(environment.prepared(&root).unwrap()["VALUE"], "prepared");
    drop(preparation);
    assert!(matches!(
        environment.prepared(&root),
        Err(user_env::UserEnvironmentError::NotPrepared)
    ));
    assert!(
        matches!(agent.prepare_environment(WorkspaceId::new(), true), Err(error) if error.code == ErrorCode::Unavailable)
    );
    let settings = WorkspaceSettingsStore::new(&root);
    assert_reserved_variable_errors(&agent, workspace, &settings);
    let invalid = LocalSettings {
        env: (0..=usagi_core::domain::settings::MAX_ENV_BINDINGS)
            .map(|i| (format!("KEY_{i}"), "value".into()))
            .collect(),
        ..LocalSettings::default()
    };
    std::fs::write(settings.path(), serde_json::to_vec(&invalid).unwrap()).unwrap();
    assert!(
        matches!(agent.prepare_environment(workspace, true), Err(error)
        if error.message == "configured launch environment is invalid")
    );
    drop(owner);
}

fn assert_reserved_variable_errors(
    agent: &SharedAgentState,
    workspace: WorkspaceId,
    settings: &usagi_core::infrastructure::store::settings::WorkspaceSettingsStore,
) {
    use usagi_core::domain::settings::LocalSettings;
    settings
        .save(&LocalSettings {
            env: BTreeMap::from([
                ("GH_TOKEN".into(), "op://private/token".into()),
                ("CARGO_TARGET_DIR".into(), "/private/build".into()),
            ]),
            ..LocalSettings::default()
        })
        .unwrap();
    assert!(
        matches!(agent.prepare_environment(workspace, true), Err(error)
            if error.code == ErrorCode::InvalidArgument
                && error.message == "Workspace Config > Env: remove reserved variables: CARGO_TARGET_DIR, GH_TOKEN")
    );
    let reserved_names: Vec<_> = (0..20).map(|i| format!("CARGO_VAR_{i:02}")).collect();
    settings
        .save(&LocalSettings {
            env: reserved_names
                .iter()
                .map(|name| (name.clone(), "private".into()))
                .collect(),
            ..LocalSettings::default()
        })
        .unwrap();
    assert!(
        matches!(agent.prepare_environment(workspace, true), Err(error)
        if error.message == format!(
            "Workspace Config > Env: remove 20 reserved variables (full list in error log): {}",
            reserved_names.join(", ")
        ))
    );
}

#[test]
#[allow(clippy::too_many_lines)] // Restored producer replay and a refused fresh launch share one owner fixture.
fn terminal_launch_replay_survives_invalid_current_environment_settings() {
    use usagi_core::domain::id::OperationId;
    use usagi_core::domain::settings::LocalSettings;
    use usagi_core::infrastructure::store::settings::WorkspaceSettingsStore;
    use usagi_daemon::usecase::terminal_owner::{
        TerminalOwner, TerminalRequestContext, TerminalResponse,
    };

    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().join("workspace");
    std::fs::create_dir(&root).unwrap();
    let sessions = Arc::new(Mutex::new(
        SessionRuntime::open_at(
            root.clone(),
            FileSessionLifecycle::new(&temporary.path().join("sessions")),
            temporary.path(),
            DaemonGeneration::new(),
            AlwaysSuccessfulGit,
            PermissiveSessionWorktreeIo,
        )
        .unwrap(),
    ));
    let snapshot = sessions.lock().unwrap().snapshot().unwrap();
    let workspace = serde_json::from_value(snapshot["workspace_id"].clone()).unwrap();
    let scope = TerminalLaunchScope {
        workspace_id: workspace,
        session_id: None,
        worktree_id: serde_json::from_value(snapshot["root_worktree_id"].clone()).unwrap(),
    };
    let workspaces = one_workspace(
        &temporary.path().join("tenants"),
        &root,
        sessions,
        workspace,
    );
    WorkspaceSettingsStore::new(&root)
        .save(&LocalSettings {
            env: BTreeMap::from([("PATH".into(), "refused".into())]),
            ..LocalSettings::default()
        })
        .unwrap();
    let environment = Arc::new(UserEnvironment::new(
        temporary.path().join("settings"),
        OpCli,
    ));
    let source = super::agent::LaunchEnvironmentSource {
        environment: Arc::clone(&environment),
        workspaces: Arc::clone(&workspaces),
    };
    assert!(
        matches!(source.prepare(workspace), Err(error) if error.code == ErrorCode::InvalidArgument)
    );

    let generation = DaemonGeneration::new();
    let mut record = reserved_terminal_record(generation);
    record.terminal.workspace_id = workspace;
    record.terminal.session_id = None;
    record.terminal.worktree_id = scope.worktree_id;
    record.operation.workspace_id = workspace;
    record.operation.session_id = None;
    let mut intent = TerminalLaunchIntent {
        request: TerminalLaunchRequest {
            profile_id: TerminalProfileId::new("login-shell").unwrap(),
            scope,
        },
        geometry: TerminalGeometry { cols: 80, rows: 24 },
        launch_operation: Some(record.operation.operation_id),
    };
    let profile = LoginShellProfile::new(BTreeMap::new(), root.clone());
    record.launch = profile.resolve(&intent.request).unwrap().snapshot;
    record.launch_digest = Some(intent.canonical_digest());
    let expected = record.terminal.clone();
    let (pty, _observations) = DaemonPty::new(
        Arc::new(TerminalPipelineMetrics::default()),
        Arc::new(SpawnedChildren::default()),
        Arc::new(ShutdownRequest::new()),
    );
    let (snapshot, _) = TerminalStoreSnapshot {
        records: vec![record],
        ..TerminalStoreSnapshot::default()
    }
    .reconcile_after_daemon_restart()
    .unwrap();
    let runtime = GenericTerminalRuntime::from_snapshot(
        generation,
        TrustedLoginShell {
            profile,
            environment: Some(Arc::clone(&environment)),
            workspaces: Some(Arc::clone(&workspaces)),
            workspace_root: root,
        },
        ShardedTerminalStore::new(sharded_state(temporary.path(), generation)),
        pty,
        SharedTerminalScopeResolver(workspaces),
        snapshot,
    )
    .unwrap();
    let mut terminal = SharedTerminal(Arc::new(Mutex::new(runtime)), Some(source));
    let context = TerminalRequestContext {
        connection: ConnectionId::new(),
        client: ClientId::new(),
        request: RequestId::new(),
    };
    assert!(matches!(
        terminal.handle(context, TerminalRequest::Launch { intent: intent.clone() }).unwrap(),
        TerminalResponse::Launch { terminal, replayed: true, .. } if terminal == expected
    ));
    intent.request.profile_id = TerminalProfileId::new("unknown-profile").unwrap();
    assert_eq!(
        terminal
            .handle(
                context,
                TerminalRequest::Launch {
                    intent: intent.clone()
                }
            )
            .unwrap_err()
            .code,
        ErrorCode::IdempotencyConflict
    );
    intent.launch_operation = Some(OperationId::new());
    intent.request.profile_id = TerminalProfileId::new("login-shell").unwrap();
    assert_eq!(
        terminal
            .handle(context, TerminalRequest::Launch { intent })
            .unwrap_err()
            .code,
        ErrorCode::InvalidArgument
    );
}

#[test]
fn terminal_profile_validation_does_not_require_environment_preparation() {
    let data = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let configured = Arc::new(UserEnvironment::new(data.path().to_path_buf(), OpCli));
    let mut request = TerminalLaunchRequest {
        profile_id: TerminalProfileId::new("login-shell").unwrap(),
        scope: TerminalLaunchScope {
            workspace_id: WorkspaceId::new(),
            session_id: Some(SessionId::new()),
            worktree_id: WorktreeId::new(),
        },
    };
    let terminal = TrustedLoginShell {
        workspaces: None,
        profile: LoginShellProfile::new(BTreeMap::new(), workspace.path().to_path_buf()),
        environment: Some(Arc::clone(&configured)),
        workspace_root: workspace.path().to_path_buf(),
    };
    terminal.validate_request(&request).unwrap();
    assert!(matches!(
        configured.prepared(workspace.path()),
        Err(user_env::UserEnvironmentError::NotPrepared)
    ));
    request.profile_id = TerminalProfileId::new("unknown-profile").unwrap();
    assert!(matches!(
        terminal.validate_request(&request),
        Err(
            usagi_core::domain::terminal_launch::TerminalLaunchValidationError::UnknownProfile { .. }
        )
    ));
}

#[test]
fn saved_environment_reaches_terminal_and_agent_with_workspace_precedence() {
    use usagi_core::domain::settings::{LocalSettings, Settings};
    use usagi_core::infrastructure::store::settings::WorkspaceSettingsStore;

    let data = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    Storage::new(data.path().to_path_buf())
        .save_settings(&Settings {
            env: BTreeMap::from([
                ("GLOBAL_ONLY".to_owned(), "global".to_owned()),
                (
                    "OP_SERVICE_ACCOUNT_TOKEN".to_owned(),
                    "daemon-only".to_owned(),
                ),
                ("SHARED".to_owned(), "global".to_owned()),
            ]),
            ..Settings::default()
        })
        .unwrap();
    WorkspaceSettingsStore::new(workspace.path())
        .save(&LocalSettings {
            env: BTreeMap::from([
                ("SHARED".to_owned(), "workspace".to_owned()),
                ("WORKSPACE_ONLY".to_owned(), "workspace".to_owned()),
            ]),
            ..LocalSettings::default()
        })
        .unwrap();

    let configured = Arc::new(UserEnvironment::new(data.path().to_path_buf(), OpCli));
    let _preparation = configured.prepare(workspace.path()).unwrap();
    let request = TerminalLaunchRequest {
        profile_id: TerminalProfileId::new("login-shell").unwrap(),
        scope: TerminalLaunchScope {
            workspace_id: WorkspaceId::new(),
            session_id: Some(SessionId::new()),
            worktree_id: WorktreeId::new(),
        },
    };
    let terminal = TrustedLoginShell {
        workspaces: None,
        profile: LoginShellProfile::new(
            BTreeMap::from([("SHELL".to_owned(), "/bin/sh".to_owned())]),
            workspace.path().to_path_buf(),
        ),
        environment: Some(Arc::clone(&configured)),
        workspace_root: workspace.path().to_path_buf(),
    }
    .resolve(&request)
    .unwrap();
    let terminal_environment = terminal
        .environment
        .iter()
        .map(|(name, value)| (name.as_str(), value.as_str()))
        .collect::<BTreeMap<_, _>>();
    assert_eq!(terminal_environment["GLOBAL_ONLY"], "global");
    assert_eq!(terminal_environment["SHARED"], "workspace");
    assert_eq!(terminal_environment["WORKSPACE_ONLY"], "workspace");
    assert!(!terminal_environment.contains_key("OP_SERVICE_ACCOUNT_TOKEN"));

    let user = configured_environment(Some(&configured), workspace.path()).unwrap();
    let agent = SpawnProvision::new(launch_environment(&user, Vec::new()), Vec::new())
        .compose_environment(&BTreeMap::new());
    assert_eq!(agent["GLOBAL_ONLY"], "global");
    assert_eq!(agent["SHARED"], "workspace");
    assert_eq!(agent["WORKSPACE_ONLY"], "workspace");
    assert!(!agent.contains_key("OP_SERVICE_ACCOUNT_TOKEN"));
}

/// The public environment both PTY owners start from names the account this
/// daemon runs as, because a keychain client in the child is indexed by it
/// (#735).
///
/// The expectation is the platform adapter's own answer, not this
/// composition re-run: what is under test here is that the composition
/// actually wires the resolved name in rather than leaving the inherited one
/// to win. That the adapter's answer is the real account is held separately
/// by `usagi-daemon`'s `terminal_user_environment` integration test, which
/// compares it against the OS.
#[test]
fn the_public_terminal_environment_names_the_user_the_daemon_runs_as() {
    let environment = terminal_environment();
    let resolved = usagi_daemon::infrastructure::os_user::effective_user_name();
    if let Some(user) = resolved.as_ref() {
        // The ordinary case on any machine with a passwd entry: the child
        // receives the resolved account, and an inherited name never wins.
        assert_eq!(environment.get("USER"), Some(user));
    } else {
        // A platform that cannot answer never invents a name. Which value
        // the fallback then picks is pinned by `terminal_profile`'s unit
        // tests, which do not need such a platform to run.
        assert!(
            environment
                .get("USER")
                .is_none_or(|value| !value.is_empty() && !value.contains('\0'))
        );
    }
    // The memoized accessor answers with the same name the adapter gives,
    // which is what every launch after the first one reads.
    assert_eq!(resolved_os_user(), resolved.as_deref());

    // Against an inherited name that is deliberately not this account, the
    // precedence is observable: dropping the resolved name from the
    // composition would export the sentinel instead.
    let sentinel = terminal_environment_from(|_| Some("inherited-sentinel".to_owned()));
    assert_eq!(
        sentinel.get("USER").map(String::as_str),
        resolved_os_user().or(Some("inherited-sentinel"))
    );
    assert!(!environment.contains_key("GH_TOKEN"));
    assert!(!environment.contains_key("OP_SERVICE_ACCOUNT_TOKEN"));
}

/// A registry holding exactly one workspace, for tests that exercise a
/// single runtime through the daemon's per-workspace resolution.
fn one_workspace(
    daemon_dir: &Path,
    root: &Path,
    runtime: SharedSessionRuntime,
    workspace_id: WorkspaceId,
) -> Workspaces {
    struct FixedOpener {
        runtime: SharedSessionRuntime,
        workspace_id: WorkspaceId,
    }
    impl TenantRuntimeOpener for FixedOpener {
        type Runtime = SharedSessionRuntime;
        fn open(&self, _: &Path, _: &Path) -> std::io::Result<OpenedTenant<SharedSessionRuntime>> {
            Ok(OpenedTenant {
                runtime: Arc::clone(&self.runtime),
                workspace_id: self.workspace_id,
            })
        }
    }
    let registry = Arc::new(TenantRegistry::new(
        daemon_dir.to_path_buf(),
        FileWorkspaceFences {
            singleton: None,
            pid: std::process::id(),
        },
        FixedOpener {
            runtime,
            workspace_id,
        },
        DEFAULT_TENANT_LIMIT,
    ));
    registry
        .adopt_initial(root)
        .expect("the fixture workspace is adopted");
    registry
}

/// A connection bound to one workspace, for tests that exercise a single
/// runtime through the per-connection resolution.
fn bound_to(
    daemon_dir: &Path,
    root: &Path,
    runtime: SharedSessionRuntime,
    workspace_id: WorkspaceId,
) -> ConnectionWorkspace {
    let workspaces = one_workspace(daemon_dir, root, runtime, workspace_id);
    let tenant = workspaces
        .workspace_at(root)
        .expect("the fixture workspace is adopted");
    ConnectionWorkspace { tenant, workspaces }
}

#[test]
fn non_git_tenant_has_no_orphan_git_candidates() {
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().join("plain-workspace");
    std::fs::create_dir(&root).unwrap();
    let sessions = Arc::new(Mutex::new(
        SessionRuntime::open_at(
            root.clone(),
            FileSessionLifecycle::new(&temporary.path().join("session-daemon")),
            temporary.path(),
            DaemonGeneration::new(),
            AlwaysSuccessfulGit,
            PermissiveSessionWorktreeIo,
        )
        .unwrap(),
    ));
    let workspace = serde_json::from_value(
        sessions.lock().unwrap().snapshot().unwrap()["workspace_id"].clone(),
    )
    .unwrap();
    let bound = bound_to(
        &temporary.path().join("tenants"),
        &root,
        sessions,
        workspace,
    );

    for apply in [false, true] {
        let result = clean_orphan_session_resources(&bound, None, apply, false, None).unwrap();
        assert_eq!(
            result["candidates"].as_array().unwrap().as_slice(),
            [] as [serde_json::Value; 0]
        );
        assert_eq!(result["removed"], 0);
        assert_eq!(result["protected"], 0);
    }
}

/// A mirror workspace and a workspace opened on one of its repositories keep
/// their session branches in the same repository. The daemon serving one of
/// them reads the other's lifecycle from the state subtree beside its own, so a
/// branch the other workspace still registers is not reclaimed — and when that
/// lifecycle cannot be read, no branch of the shared repository is.
#[test]
fn orphan_cleanup_keeps_a_branch_another_workspace_of_the_repository_registers() {
    use usagi_core::domain::session_lifecycle::{
        LifecycleEvent, OperationJournal, OperationStatus, WorkspaceLifecycleState,
    };
    use usagi_core::infrastructure::git::GitRunner as _;
    use usagi_core::infrastructure::store::lifecycle::DaemonLifecycleStore;

    let temporary = tempfile::tempdir().unwrap();
    let base = temporary.path().canonicalize().unwrap();
    let mirror = base.join("ws");
    let alpha = mirror.join("alpha");
    std::fs::create_dir_all(&alpha).unwrap();
    let git = |args: &[&str]| {
        let output = SystemGit.run(&alpha, args).unwrap();
        assert!(output.success, "git {args:?}: {}", output.stderr);
        output.stdout
    };
    git(&["init", "-q", "-b", "main"]);
    git(&["config", "user.name", "Clean"]);
    git(&["config", "user.email", "clean@example.com"]);
    git(&["config", "commit.gpgsign", "false"]);
    git(&["commit", "-q", "--allow-empty", "-m", "root"]);
    git(&["branch", "usagi/gone"]);
    // Merged and checked out nowhere: only the lifecycle of the mirror
    // workspace says that a session still owns it.
    git(&["branch", "usagi/live"]);

    let tenants = base.join("tenants");
    let other = usagi_core::infrastructure::workspace_state::resolve(&tenants, &mirror).unwrap();
    let store = DaemonLifecycleStore::new(other.dir());
    let now = chrono::Utc::now();
    store
        .initialize(
            &WorkspaceLifecycleState::new(WorkspaceId::new(), now),
            &mirror,
        )
        .unwrap();
    let generation = DaemonGeneration::new();
    let reserve = LifecycleEvent::ReserveCreate {
        name: "live".into(),
        role_id: None,
        parent_session_id: None,
        creator_agent_id: None,
        creator_continuation: None,
        operation: OperationJournal {
            operation_id: usagi_core::domain::id::OperationId::new(),
            owner_daemon_generation: generation,
            status: OperationStatus::Accepted,
            execution_attempt: 1,
            progress_revision: 0,
            semantic_key: "create:live".into(),
        },
    };
    store.apply(generation, reserve, now).unwrap();

    let sessions = Arc::new(Mutex::new(
        SessionRuntime::open_at(
            alpha.clone(),
            FileSessionLifecycle::new(&base.join("session-daemon")),
            &base,
            DaemonGeneration::new(),
            AlwaysSuccessfulGit,
            PermissiveSessionWorktreeIo,
        )
        .unwrap(),
    ));
    // An empty session list proves nothing and would protect every candidate,
    // so the workspace registers a session of its own.
    perform_create(
        &sessions,
        &AlwaysSuccessfulGit,
        &usagi_core::domain::id::OperationId::new().to_string(),
        &serde_json::json!({"name": "own"}),
    )
    .unwrap();
    let workspace = serde_json::from_value(
        sessions.lock().unwrap().snapshot().unwrap()["workspace_id"].clone(),
    )
    .unwrap();
    let bound = bound_to(&tenants, &alpha, sessions, workspace);
    let branches = || git(&["for-each-ref", "--format=%(refname:short)", "refs/heads/"]);

    let applied = clean_orphan_session_resources(&bound, None, true, false, None).unwrap();
    assert_eq!(applied["removed"], 1, "{applied}");
    assert_eq!(branches(), "main\nusagi/live\n");

    // Unreadable evidence is not "no sessions": every branch of the shared
    // repository stays, including one no workspace registers.
    git(&["branch", "usagi/gone"]);
    std::fs::write(store.state_path(), "{ not json").unwrap();
    let inventory = clean_orphan_session_resources(&bound, None, false, false, None).unwrap();
    assert_eq!(
        inventory["candidates"].as_array().unwrap().as_slice(),
        [] as [serde_json::Value; 0]
    );
    let withheld = inventory["withheld"].as_array().unwrap();
    assert_eq!(withheld.len(), 1, "{inventory}");
    let line = withheld[0].as_str().unwrap();
    assert!(
        line.contains("(usagi/gone, usagi/live)") && line.contains(other.dir().to_str().unwrap()),
        "{line}"
    );
    assert_eq!(branches(), "main\nusagi/gone\nusagi/live\n");

    // A document that does not exist registers no session: nothing is
    // withheld, and both branches are ordinary candidates again.
    std::fs::remove_file(store.state_path()).unwrap();
    let inventory = clean_orphan_session_resources(&bound, None, false, false, None).unwrap();
    assert_eq!(inventory["candidates"].as_array().unwrap().len(), 2);
    assert_eq!(inventory["withheld"], serde_json::json!([]));
}

fn provision_context(session: Option<SessionId>) -> ProvisionContext {
    ProvisionContext {
        mode: usagi_core::domain::agent::LaunchMode::Interactive,
        model: None,
        resume: false,
        scope: usagi_core::domain::agent::LaunchScope {
            workspace_id: WorkspaceId::new(),
            session_id: session,
            worktree_id: WorktreeId::new(),
        },
        inject_mcp: true,
    }
}

/// Every consumer of the Agent child's data home must agree on the base the
/// daemon actually runs from, in all three runtime modes and under a custom
/// `$USAGI_HOME`. Before #608 the base was guessed as the selected
/// directory's `parent()`, which is correct only for `dev/` and `local/`:
/// production selects the base itself, so the guess handed the child — and
/// the sandbox — the directory *above* the data home.
#[test]
fn the_agent_child_data_home_follows_the_runtime_mode_in_every_channel() {
    use usagi_core::domain::settings::Settings;

    let context = provision_context(Some(SessionId::new()));
    for mode in [
        paths::RuntimeMode::Production,
        paths::RuntimeMode::Development,
        paths::RuntimeMode::Local,
    ] {
        // One custom `$USAGI_HOME` per mode, so a value read from the wrong
        // directory cannot be satisfied by another mode's leftovers.
        let home = tempfile::tempdir_in("/tmp").unwrap();
        let base = home.path();
        let selected = paths::DataHome::new(base, mode).selected();

        // The daemon holds only its selected directory; this is the one
        // place the mode-neutral base is recovered from it.
        let data_home = paths::DataHome::from_selected(&selected, mode);
        assert_eq!(data_home.base(), base);
        assert_eq!(data_home.selected(), selected);

        // 1. Child env: the base plus the mode that re-selects `selected`.
        let environment = mcp_environment(&context, &data_home, Path::new("/repo")).unwrap();
        let value = |name: &str| {
            environment
                .iter()
                .find(|(variable, _)| variable.as_str() == name)
                .map_or_else(|| panic!("{name} is injected"), |(_, value)| value.clone())
        };
        let child_home = PathBuf::from(value(usagi_core::infrastructure::paths::DATA_DIR_ENV));
        assert_eq!(child_home, base);
        let child_mode = value(usagi_core::infrastructure::paths::RUNTIME_MODE_ENV);
        assert_eq!(child_mode, mode.as_env_value());
        // Re-applying the announced mode lands the child on the daemon's
        // own directory — the round trip the E2E pins end to end. The
        // artifact default is passed as the fallback so a dropped wire
        // spelling would resolve somewhere else instead of passing.
        assert_eq!(
            paths::DataHome::new(
                &child_home,
                paths::RuntimeMode::from_env_value(Some(&child_mode), paths::DEFAULT_RUNTIME_MODE)
            )
            .selected(),
            selected
        );

        // 2. Settings source: the selected directory the daemon writes.
        std::fs::create_dir_all(&selected).unwrap();
        Storage::new(&selected)
            .save_settings(&Settings {
                memory_enabled: false,
                ..Settings::default()
            })
            .unwrap();
        assert!(
            !configured_mcp_tools(&data_home.selected(), home.path())
                .unwrap()
                .families
                .memory
        );

        // 3. Root sandbox scope: daemon bootstrap is brokered out of process,
        // so neither the selected directory nor its mode-neutral base is writable.
        let roots =
            claude_writable_roots(SandboxMode::Root, Path::new("/repo/.usagi/sessions/work"));
        assert!(roots.is_empty(), "{roots:?}");
    }
}

#[test]
fn managed_mcp_child_inherits_the_daemons_explicit_trust_root() {
    const FIXTURE: &str = "USAGI_TRUST_ROOT_TEST_CHILD";
    if std::env::var_os(FIXTURE).is_none() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "runtime::daemon::tests::managed_mcp_child_inherits_the_daemons_explicit_trust_root",
                "--nocapture",
            ])
            .env(FIXTURE, "1")
            .env(paths::TRUST_ROOT_ENV, "/managed")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }
    let mut context = provision_context(Some(SessionId::new()));
    let home = paths::DataHome::new("/managed/state", paths::RuntimeMode::Local);
    let environment = mcp_environment(&context, &home, Path::new("/managed/repo")).unwrap();
    assert!(
        environment
            .iter()
            .any(|(name, value)| name.as_str() == paths::TRUST_ROOT_ENV && value == "/managed")
    );
    assert!(
        mcp_environment_allowlist(&context)
            .iter()
            .any(|name| name.as_str() == paths::TRUST_ROOT_ENV)
    );
    context.inject_mcp = false;
    assert_eq!(
        mcp_environment(&context, &home, Path::new("/managed/repo")).unwrap(),
        [] as [(
            usagi_core::domain::agent::EnvironmentVariableName,
            std::string::String
        ); 0]
    );
}

#[test]
fn root_agent_writable_roots_include_only_provider_state() {
    std::fs::create_dir_all("target").unwrap();
    let fixture = tempfile::tempdir_in("target").unwrap();
    let home = fixture.path().join("home");
    std::fs::create_dir_all(&home).unwrap();

    let roots = root_agent_writable_roots(Some(&home), DefaultModel::OpenAi).unwrap();
    assert_eq!(roots, [home.join(".codex").canonicalize().unwrap()]);
    assert!(!roots.contains(&fixture.path().canonicalize().unwrap()));

    // Each provider gets only its own state: the grant is keyed by provider.
    let claude = root_agent_writable_roots(Some(&home), DefaultModel::Claude).unwrap();
    assert_eq!(claude, [home.join(".claude").canonicalize().unwrap()]);

    let roots = root_agent_writable_roots(Some(&home), DefaultModel::Agy).unwrap();
    assert_eq!(
        roots,
        [home
            .join(".gemini/antigravity-cli/conversations")
            .canonicalize()
            .unwrap()]
    );
    assert!(!roots.contains(&fixture.path().canonicalize().unwrap()));

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;

        let hostile_home = fixture.path().join("hostile-home");
        let outside = fixture.path().join("outside");
        std::fs::create_dir_all(&hostile_home).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        symlink(&outside, hostile_home.join(".gemini")).unwrap();
        assert_eq!(
            root_agent_writable_roots(Some(&hostile_home), DefaultModel::Agy),
            Err(ClaudeSandboxPolicyError::InvalidWritableRoot)
        );
        assert!(!outside.join("antigravity-cli").exists());
    }

    let roots = root_agent_writable_roots(None, DefaultModel::Claude).unwrap();
    assert_eq!(roots, [] as [std::path::PathBuf; 0]);
}

#[test]
fn agy_workspace_documents_are_scoped_and_shell_safe() {
    let command = "/Applications/Usagi's Tools/usagi";
    let (mcp, hooks) = agy_workspace_documents(command, true);
    assert_eq!(
        hooks["usagi-runtime"]["PreInvocation"][1]["command"],
        format!("{} agy-system-prompt", shell_quote(command))
    );
    let (prompt_only_mcp, prompt_only_hooks) = agy_workspace_documents(command, false);
    assert_eq!(prompt_only_mcp, serde_json::json!({"mcpServers":{}}));
    assert_eq!(
        prompt_only_hooks["usagi-runtime"]
            .as_object()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        prompt_only_hooks["usagi-runtime"]["PreInvocation"][0]["command"],
        format!("{} agy-system-prompt", shell_quote(command))
    );

    assert_eq!(mcp["mcpServers"]["usagi"]["command"], command);
    assert_eq!(
        mcp["mcpServers"]["usagi"]["args"],
        serde_json::json!(["mcp"])
    );
    assert_eq!(hooks.as_object().unwrap().len(), 1);
    let integration = &hooks["usagi-runtime"];
    let command = integration["PreInvocation"][0]["command"].as_str().unwrap();
    assert!(command.starts_with("'/Applications/Usagi'\"'\"'s Tools/usagi'"));
    assert!(command.ends_with("agent-phase running --hook-event PreInvocation"));
    assert_eq!(
        integration["PreToolUse"][0]["matcher"],
        serde_json::json!("*")
    );
    assert_eq!(
        integration["PostToolUse"][0]["hooks"][0]["command"],
        serde_json::json!(format!(
            "{} agent-phase running --hook-event PostToolUse",
            shell_quote("/Applications/Usagi's Tools/usagi")
        ))
    );
    assert_eq!(
        integration["Stop"][0]["command"],
        serde_json::json!(format!(
            "{} agent-phase ended --hook-event Stop",
            shell_quote("/Applications/Usagi's Tools/usagi")
        ))
    );

    std::fs::create_dir_all("target").unwrap();
    let fixture = tempfile::tempdir_in("target").unwrap();
    let data_home = paths::DataHome::new(fixture.path(), paths::RuntimeMode::Production);
    let workspace = WorkspaceId::new();
    let plugin_workspace =
        materialize_agy_workspace(&data_home, workspace, Path::new(command), true).unwrap();
    let expected = fixture
        .path()
        .join("agent-integrations")
        .join(workspace.to_string())
        .join("agy")
        .join("workspace")
        .canonicalize()
        .unwrap();
    assert_eq!(plugin_workspace, expected);
    let plugin = plugin_workspace.join(".agents");
    for document in ["mcp_config.json", "hooks.json"] {
        assert!(plugin.join(document).is_file());
    }
    assert!(
        !fixture
            .path()
            .join(".gemini/config/plugins/usagi-runtime")
            .exists(),
        "managed launch material must not become a global AGY plugin"
    );

    let sandbox_home = fixture.path().join("home");
    std::fs::create_dir(&sandbox_home).unwrap();
    let writable = agent_writable_roots(
        SandboxMode::Root,
        Path::new("/workspace"),
        None,
        Some(&sandbox_home),
        DefaultModel::Agy,
        &data_home,
        Some(workspace),
        None,
    )
    .unwrap();
    assert!(writable.iter().all(|root| {
        !plugin_workspace.starts_with(root) && !root.starts_with(&plugin_workspace)
    }));
}

#[test]
fn agent_writable_roots_gates_memory_store_on_enabled_workspace() {
    std::fs::create_dir_all("target").unwrap();
    let fixture = tempfile::tempdir_in("target").unwrap();
    let data_home = paths::DataHome::new(fixture.path(), paths::RuntimeMode::Production);
    let workspace = WorkspaceId::new();
    let sandbox_home = fixture.path().join("home");
    std::fs::create_dir(&sandbox_home).unwrap();
    let expected_memory_dir = data_home
        .selected()
        .join("agent-memory")
        .join(workspace.to_string());

    let enabled = super::agent_provisioning::ConfiguredMcpTools {
        families: usagi_core::domain::agent::mcp_tools::McpToolFamilies { memory: true },
    };
    let disabled = super::agent_provisioning::ConfiguredMcpTools {
        families: usagi_core::domain::agent::mcp_tools::McpToolFamilies { memory: false },
    };
    assert_eq!(
        super::agent_provisioning::memory_workspace_for_tools(Some(&enabled), workspace),
        Some(workspace)
    );
    assert_eq!(
        super::agent_provisioning::memory_workspace_for_tools(Some(&disabled), workspace),
        None
    );
    assert_eq!(
        super::agent_provisioning::memory_workspace_for_tools(None, workspace),
        None
    );

    let without_memory = agent_writable_roots(
        SandboxMode::Root,
        Path::new("/workspace"),
        None,
        Some(&sandbox_home),
        DefaultModel::Agy,
        &data_home,
        None,
        None,
    )
    .unwrap();
    assert!(!expected_memory_dir.exists());

    let with_memory = agent_writable_roots(
        SandboxMode::Root,
        Path::new("/workspace"),
        None,
        Some(&sandbox_home),
        DefaultModel::Agy,
        &data_home,
        Some(workspace),
        None,
    )
    .unwrap();
    let memory_root = expected_memory_dir.canonicalize().unwrap();
    assert!(with_memory.contains(&memory_root));
    assert!(!without_memory.contains(&memory_root));

    let with_claim = super::dispatch::mcp_claim_response_body(
        "cred-1",
        Path::new("/workspace"),
        Some(&memory_root),
        true,
    );
    assert_eq!(with_claim["credential"], "cred-1");
    assert_eq!(with_claim["store_root"], "/workspace");
    assert_eq!(with_claim["is_root"], true);
    assert_eq!(
        with_claim["memory_root"],
        paths::wire_workspace_root(&memory_root)
    );

    let without_claim =
        super::dispatch::mcp_claim_response_body("cred-2", Path::new("/workspace"), None, false);
    assert_eq!(without_claim["credential"], "cred-2");
    assert_eq!(without_claim["store_root"], "/workspace");
    assert_eq!(without_claim["is_root"], false);
    assert!(without_claim.get("memory_root").is_none());
}

#[test]
fn agy_workspace_arguments_materialize_only_outside_the_write_surface() {
    std::fs::create_dir_all("target").unwrap();
    let fixture = tempfile::tempdir_in("target").unwrap();
    let data_home = paths::DataHome::new(fixture.path(), paths::RuntimeMode::Production);
    let workspace = WorkspaceId::new();
    let repository = fixture.path().join("repo");
    let worktree = repository.join(".usagi/sessions/issue");
    std::fs::create_dir_all(&worktree).unwrap();
    let repository = repository.canonicalize().unwrap();
    let worktree = worktree.canonicalize().unwrap();
    let policy = SandboxPolicyInputs {
        mode: SandboxMode::Root,
        agent: DefaultModel::Agy,
        workspace_root: &repository,
        launch_roots: &[],
        tmpdir: None,
        home: None,
        cache_dir: None,
        backend: None,
        passthrough: false,
        read_only_roots: &[],
    };
    let (prompt_arguments, prompt_integration) = agy_workspace_arguments(
        &data_home,
        workspace,
        Path::new("usagi"),
        false,
        false,
        &policy,
        &worktree,
    )
    .unwrap();
    let prompt_integration = prompt_integration.unwrap();
    assert!(prompt_integration.ends_with("agy/prompt-only"));
    let prompt_alias = repository
        .join(".usagi")
        .join(agy_workspace_alias_name(&prompt_integration));
    assert_eq!(
        prompt_arguments,
        [
            "--add-dir".to_owned(),
            prompt_alias.to_str().unwrap().to_owned()
        ]
    );
    assert_eq!(
        std::fs::read_link(&prompt_alias).unwrap(),
        prompt_integration
    );
    let (arguments, isolated) = agy_workspace_arguments(
        &data_home,
        workspace,
        Path::new("usagi"),
        true,
        false,
        &policy,
        &repository,
    )
    .unwrap();
    let isolated = isolated.unwrap();
    let alias = repository
        .join(".usagi")
        .join(agy_workspace_alias_name(&isolated));
    assert_ne!(alias, prompt_alias, "variants must not share one alias");
    assert_eq!(
        arguments,
        ["--add-dir".to_owned(), alias.to_str().unwrap().to_owned()]
    );
    assert_eq!(std::fs::read_link(&alias).unwrap(), isolated);

    let temporary = tempfile::tempdir().unwrap();
    let temporary_data = paths::DataHome::new(temporary.path(), paths::RuntimeMode::Production);
    let temporary_policy = SandboxPolicyInputs {
        tmpdir: Some(temporary.path()),
        ..policy
    };
    assert!(
        agy_workspace_arguments(
            &temporary_data,
            workspace,
            Path::new("usagi"),
            true,
            false,
            &temporary_policy,
            &worktree,
        )
        .is_err()
    );
    assert!(!temporary.path().join("agent-integrations").exists());
}

/// AGY sorts its workspaces and runs commands in the first one, so the alias
/// must follow every working directory a launch can have, and the integration
/// must stay readable through it.
#[test]
fn agy_workspace_alias_keeps_the_worktree_as_the_command_directory() {
    std::fs::create_dir_all("target").unwrap();
    let fixture = tempfile::tempdir_in("target").unwrap();
    let repository = fixture.path().join("repo");
    std::fs::create_dir(&repository).unwrap();
    let repository = repository.canonicalize().unwrap();
    let integration = fixture.path().join("integration");
    std::fs::create_dir_all(integration.join(".agents")).unwrap();
    std::fs::write(integration.join(".agents/hooks.json"), "{}").unwrap();
    let integration = integration.canonicalize().unwrap();

    // `.usagi/` is created when the workspace has none yet.
    let alias = publish_agy_workspace_alias(&repository, &integration).unwrap();
    assert_eq!(
        alias,
        repository
            .join(".usagi")
            .join(agy_workspace_alias_name(&integration))
    );
    assert_eq!(
        std::fs::read(alias.join(".agents/hooks.json")).unwrap(),
        b"{}"
    );
    // Republishing an unchanged alias keeps it.
    assert_eq!(
        publish_agy_workspace_alias(&repository, &integration).unwrap(),
        alias
    );
    // A stale target is replaced atomically, leaving no staging entry.
    std::fs::remove_file(&alias).unwrap();
    std::os::unix::fs::symlink(fixture.path(), &alias).unwrap();
    assert_eq!(
        publish_agy_workspace_alias(&repository, &integration).unwrap(),
        alias
    );
    assert_eq!(std::fs::read_link(&alias).unwrap(), integration);
    let mut entries = std::fs::read_dir(repository.join(".usagi"))
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect::<Vec<_>>();
    entries.sort();
    assert_eq!(entries, [alias.file_name().unwrap().to_owned()]);

    for working_directory in [
        repository.clone(),
        repository.join(".usagi/sessions/issue"),
        repository.join(".usagi/sessions/zzz"),
        repository.join(".usagi/sessions/~"),
    ] {
        let (arguments, read_only) =
            agy_arguments_for_integration(&working_directory, &alias, &integration).unwrap();
        assert_eq!(
            arguments,
            ["--add-dir".to_owned(), alias.to_str().unwrap().to_owned()]
        );
        assert_eq!(read_only.as_deref(), Some(integration.as_path()));
    }
    // A working directory that would sort after the alias fails closed rather
    // than letting AGY run commands inside the read-only integration.
    assert!(agy_arguments_for_integration(&alias, &alias, &integration).is_err());
    assert!(
        agy_arguments_for_integration(&repository.join(".usagi/zzz"), &alias, &integration)
            .is_err()
    );

    // User content at the alias path is never replaced.
    let occupied = fixture.path().join("occupied");
    std::fs::create_dir_all(occupied.join(".usagi")).unwrap();
    let occupied = occupied.canonicalize().unwrap();
    let occupant = occupied
        .join(".usagi")
        .join(agy_workspace_alias_name(&integration));
    std::fs::write(&occupant, "user").unwrap();
    assert!(publish_agy_workspace_alias(&occupied, &integration).is_err());
    assert_eq!(std::fs::read(&occupant).unwrap(), b"user");
    std::fs::remove_file(&occupant).unwrap();
    std::fs::create_dir(&occupant).unwrap();
    assert!(publish_agy_workspace_alias(&occupied, &integration).is_err());
    assert!(occupant.is_dir());
    // The alias keeps the spelling of the workspace root the working
    // directory is derived from, so both sort consistently.
    let spelled = fixture.path().canonicalize().unwrap().join("spelled");
    std::os::unix::fs::symlink(&repository, &spelled).unwrap();
    let spelled_alias = publish_agy_workspace_alias(&spelled, &integration).unwrap();
    assert_eq!(
        spelled_alias,
        spelled.join(".usagi").join(alias.file_name().unwrap())
    );
    assert!(
        agy_arguments_for_integration(
            &spelled.join(".usagi/sessions/issue"),
            &spelled_alias,
            &integration
        )
        .is_ok()
    );
    assert!(publish_agy_workspace_alias(Path::new("repo"), &integration).is_err());
    // A missing workspace or a `.usagi` that is not a real directory fails.
    assert!(publish_agy_workspace_alias(&fixture.path().join("missing"), &integration).is_err());
    let redirected = fixture.path().join("redirected");
    std::fs::create_dir(&redirected).unwrap();
    std::os::unix::fs::symlink(fixture.path(), redirected.join(".usagi")).unwrap();
    assert!(publish_agy_workspace_alias(&redirected, &integration).is_err());
}

/// AGY rewrites `bin/agentapi` in place, which never changes an existing
/// file's mode, so the anchor must be executable for `run_command` to work.
#[test]
fn agy_writable_paths_keep_the_agentapi_helper_executable() {
    use std::os::unix::fs::PermissionsExt as _;

    assert_eq!(agentapi_repair_mode(0o100_600), Some(0o700));
    assert_eq!(agentapi_repair_mode(0o644), Some(0o744));
    assert_eq!(agentapi_repair_mode(0o4_600), Some(0o700));
    assert_eq!(agentapi_repair_mode(0o755), None);
    assert_eq!(agentapi_repair_mode(0o700), None);

    assert_eq!(
        prepare_agy_writable_paths(None).unwrap(),
        Vec::<PathBuf>::new()
    );
    std::fs::create_dir_all("target").unwrap();
    let fixture = tempfile::tempdir_in("target").unwrap();
    let home = fixture.path().canonicalize().unwrap();
    let state = home.join(".gemini/antigravity-cli");
    let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o7777;

    let granted = prepare_agy_writable_paths(Some(&home)).unwrap();
    let expected = [
        "conversations",
        "brain",
        "presence",
        "crashes",
        "conversation_summaries.db",
        "conversation_summaries.db-shm",
        "conversation_summaries.db-wal",
        "bin/agentapi",
    ]
    .map(|relative| state.join(relative));
    assert_eq!(granted, expected);
    assert_eq!(mode(&state.join("bin/agentapi")), 0o700);
    assert_eq!(mode(&state.join("conversation_summaries.db")), 0o600);
    assert!(
        !granted.iter().any(|path| path == &state.join("bin")),
        "bin/ itself must stay read-only"
    );

    // An anchor left without the execute bit by an earlier release is
    // repaired, while the SQLite files keep their private mode.
    let agentapi = state.join("bin/agentapi");
    std::fs::write(&agentapi, "#!/bin/sh\nexit 0\n").unwrap();
    std::fs::set_permissions(&agentapi, std::fs::Permissions::from_mode(0o600)).unwrap();
    prepare_agy_writable_paths(Some(&home)).unwrap();
    assert_eq!(mode(&agentapi), 0o700);
    assert_eq!(std::fs::read(&agentapi).unwrap(), b"#!/bin/sh\nexit 0\n");
    assert!(
        std::process::Command::new(&agentapi)
            .status()
            .unwrap()
            .success()
    );
    // AGY's own executable helper is left as it is.
    std::fs::set_permissions(&agentapi, std::fs::Permissions::from_mode(0o755)).unwrap();
    prepare_agy_writable_paths(Some(&home)).unwrap();
    assert_eq!(mode(&agentapi), 0o755);

    // A symlinked or foreign anchor fails closed instead of being followed.
    std::fs::remove_file(&agentapi).unwrap();
    std::os::unix::fs::symlink(home.join("elsewhere"), &agentapi).unwrap();
    assert!(prepare_agy_writable_paths(Some(&home)).is_err());
    assert!(!home.join("elsewhere").exists());
    std::fs::remove_file(&agentapi).unwrap();
    std::fs::create_dir(&agentapi).unwrap();
    assert!(prepare_agy_writable_paths(Some(&home)).is_err());
    std::fs::remove_dir(&agentapi).unwrap();
    std::fs::remove_dir_all(state.join("presence")).unwrap();
    std::os::unix::fs::symlink(&home, state.join("presence")).unwrap();
    assert!(prepare_agy_writable_paths(Some(&home)).is_err());
    assert!(prepare_agy_writable_paths(Some(&home.join("missing"))).is_err());
}

#[test]
fn agy_workspace_arguments_reject_invalid_materialization_inputs() {
    std::fs::create_dir_all("target").unwrap();
    let fixture = tempfile::tempdir_in("target").unwrap();
    let data_home = paths::DataHome::new(fixture.path(), paths::RuntimeMode::Production);
    let workspace = WorkspaceId::new();
    let repository = fixture.path().join("repo");
    std::fs::create_dir(&repository).unwrap();
    let repository = repository.canonicalize().unwrap();
    let policy = SandboxPolicyInputs {
        mode: SandboxMode::Root,
        agent: DefaultModel::Agy,
        workspace_root: &repository,
        launch_roots: &[],
        tmpdir: None,
        home: None,
        cache_dir: None,
        backend: None,
        passthrough: false,
        read_only_roots: &[],
    };
    let missing_data = paths::DataHome::new(
        fixture.path().join("missing-data"),
        paths::RuntimeMode::Production,
    );
    assert!(
        agy_workspace_arguments(
            &missing_data,
            workspace,
            Path::new("usagi"),
            true,
            true,
            &policy,
            &repository,
        )
        .is_err()
    );
    let missing_workspace = SandboxPolicyInputs {
        workspace_root: &fixture.path().join("missing-workspace"),
        ..policy
    };
    assert!(
        agy_workspace_arguments(
            &data_home,
            workspace,
            Path::new("usagi"),
            true,
            false,
            &missing_workspace,
            &repository,
        )
        .is_err()
    );

    #[cfg(unix)]
    {
        use std::{ffi::OsString, os::unix::ffi::OsStringExt as _};

        let invalid_command = PathBuf::from(OsString::from_vec(vec![0xff]));
        let invalid_alias = repository.join(OsString::from_vec(vec![b'z', 0xff]));
        assert!(agy_arguments_for_integration(&repository, &invalid_alias, &repository).is_err());
        assert!(
            agy_workspace_arguments(
                &data_home,
                WorkspaceId::new(),
                &invalid_command,
                true,
                true,
                &policy,
                &repository,
            )
            .is_err()
        );

        #[cfg(target_os = "linux")]
        {
            let non_utf8_root = fixture
                .path()
                .join(OsString::from_vec(vec![b'n', b'o', b'n', b'-', 0xff]));
            std::fs::create_dir(&non_utf8_root).unwrap();
            let non_utf8_data =
                paths::DataHome::new(&non_utf8_root, paths::RuntimeMode::Production);
            assert!(
                agy_workspace_arguments(
                    &non_utf8_data,
                    WorkspaceId::new(),
                    Path::new("usagi"),
                    true,
                    true,
                    &policy,
                    &repository,
                )
                .is_err()
            );
        }
    }
}

#[test]
fn agy_integration_rejects_every_effective_sandbox_write_surface() {
    let roots = [PathBuf::from("/repo/.usagi/sessions/agy")];
    let policy = SandboxPolicyInputs {
        mode: SandboxMode::Session,
        agent: DefaultModel::Agy,
        workspace_root: Path::new("/repo"),
        launch_roots: &roots,
        tmpdir: Some(Path::new("/custom/tmpdir")),
        home: Some(Path::new("/home/dev")),
        cache_dir: Some(Path::new("/private/var/folders/ab/cd/C")),
        backend: None,
        passthrough: false,
        read_only_roots: &[],
    };
    for target in [
        "/tmp/usagi/agent-integrations",
        "/var/tmp/usagi/agent-integrations",
        "/custom/tmpdir/agent-integrations",
        "/repo/.usagi/sessions/agy/private-plugin",
        "/repo/daemon-data/agent-integrations",
        "/home/dev/.gemini/antigravity-cli/conversations/private-plugin",
    ] {
        assert_eq!(
            validate_isolated_sandbox_root(&policy, Path::new(target)),
            Err(ClaudeSandboxPolicyError::ProtectedWorkspaceAncestor),
            "{target} must fail closed"
        );
    }
    assert_eq!(
        validate_isolated_sandbox_root(
            &policy,
            Path::new("/daemon/agent-integrations/workspace/agy")
        ),
        Ok(())
    );
    assert_eq!(
        validate_isolated_sandbox_root(&policy, Path::new("/home/dev/.gemini/private-plugin")),
        Ok(()),
        "AGY global customization is no longer part of the write surface"
    );
}

#[test]
fn agent_memory_root_is_shared_by_workspace_and_outside_the_checkout() {
    use std::os::unix::fs::PermissionsExt as _;

    std::fs::create_dir_all("target").unwrap();
    let fixture = tempfile::tempdir_in("target").unwrap();
    let data_home = paths::DataHome::new(fixture.path(), paths::RuntimeMode::Production);
    let workspace = WorkspaceId::new();

    let repo = fixture.path().join("repo");
    std::fs::create_dir_all(repo.join(".usagi/memory")).unwrap();
    std::fs::write(
        repo.join(".usagi/memory/legacy.md"),
        "---\nname: legacy\ntitle: Legacy note\ntype: project\ncreated_at: 2026-06-17T00:00:00Z\nupdated_at: 2026-06-17T00:00:00Z\n---\nMigrated once.\n",
    )
    .unwrap();

    let root = root_memory_store_root(&data_home, workspace, Some(&repo)).unwrap();

    assert_eq!(
        root,
        fixture
            .path()
            .join("agent-memory")
            .join(workspace.to_string())
            .canonicalize()
            .unwrap()
    );
    assert!(root.join(".usagi/memory").is_dir());
    assert!(root.join(".usagi/memory/legacy.md").is_file());
    assert_eq!(
        std::fs::metadata(&root).unwrap().permissions().mode() & 0o777,
        0o700
    );
}

#[test]
fn agent_memory_root_tightens_a_chain_left_by_an_earlier_release() {
    use std::os::unix::fs::PermissionsExt as _;

    std::fs::create_dir_all("target").unwrap();
    let fixture = tempfile::tempdir_in("target").unwrap();
    let data_home = paths::DataHome::new(fixture.path(), paths::RuntimeMode::Production);
    let workspace = WorkspaceId::new();
    let agent_memory = fixture.path().join("agent-memory");
    let requested = agent_memory.join(workspace.to_string());
    let chain = [
        agent_memory.clone(),
        requested.clone(),
        requested.join(".usagi"),
        requested.join(".usagi/memory"),
    ];
    // Earlier releases left every directory but the workspace at the umask.
    std::fs::create_dir_all(requested.join(".usagi/memory")).unwrap();
    for directory in &chain {
        std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    std::fs::set_permissions(&requested, std::fs::Permissions::from_mode(0o700)).unwrap();

    let root = root_memory_store_root(&data_home, workspace, None).unwrap();

    assert_eq!(root, requested.canonicalize().unwrap());
    for directory in &chain {
        assert_eq!(
            std::fs::metadata(directory).unwrap().permissions().mode() & 0o777,
            0o700,
            "{}",
            directory.display()
        );
    }
}

#[test]
fn bootstrap_broker_accepts_only_ping_start_and_stop() {
    let launches = std::cell::Cell::new(0_u8);
    let count = |request| {
        handle_bootstrap_broker_request(
            request,
            || {
                launches.set(launches.get() + 1);
                Ok(())
            },
            || false,
        )
    };

    assert_eq!(count(BROKER_PING), BrokerOutcome::served(true));
    assert_eq!(launches.get(), 0);
    assert_eq!(count(BROKER_START), BrokerOutcome::served(true));
    assert_eq!(launches.get(), 1);
    // An unknown byte is refused without starting anything, and without
    // ending the broker: a stray peer must not be able to retire it.
    assert_eq!(count(b'Z'), BrokerOutcome::served(false));
    assert_eq!(launches.get(), 1);
    assert_eq!(
        handle_bootstrap_broker_request(
            BROKER_START,
            || Err(std::io::Error::other("launch refused")),
            || false,
        ),
        BrokerOutcome::served(false)
    );
    // Stop is the one request that ends the loop, and it starts no daemon.
    assert_eq!(count(BROKER_STOP), BrokerOutcome::RETIRE);
    assert_eq!(launches.get(), 1);

    // A daemon that came back between the decision to retire and this point
    // vetoes it: retiring would leave it with no broker to outlive it, which
    // is the one state the broker exists to prevent.
    assert_eq!(
        handle_bootstrap_broker_request(BROKER_STOP, || Ok(()), || true),
        BrokerOutcome::served(false)
    );
}

/// The broker exists so that a sandboxed client can cold-start a daemon it
/// cannot spawn itself. Retiring next to a live daemon would remove exactly
/// the helper that daemon's death is going to need.
#[test]
fn an_idle_broker_retires_only_once_no_daemon_is_left_to_outlive() {
    let timeout = Duration::from_secs(60);
    assert!(broker_may_retire(Duration::from_secs(60), timeout, false));
    assert!(broker_may_retire(Duration::from_secs(600), timeout, false));
    assert!(!broker_may_retire(Duration::from_secs(59), timeout, false));
    for idle in [Duration::ZERO, Duration::from_hours(24)] {
        assert!(
            !broker_may_retire(idle, timeout, true),
            "a live daemon must keep its broker"
        );
    }
}

/// A broker whose endpoint was removed underneath it can never be reached
/// again — not by a client, and not by the retirement request its own idle
/// watch sends. That state has to be told apart from a broker that is merely
/// idle, because only the first one has to leave without being asked.
#[test]
fn an_unreachable_broker_endpoint_is_not_mistaken_for_an_idle_one() {
    // `/tmp` keeps the path inside the platform limit for a socket name.
    let fixture = tempfile::tempdir_in("/tmp").unwrap();
    let socket = fixture.path().join("broker.sock");
    assert!(
        !broker_endpoint_present(&socket),
        "a path that was never bound is not an endpoint"
    );

    let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
    assert!(broker_endpoint_present(&socket));

    // A regular file at the same path is not the endpoint either: only a
    // socket can carry the retirement request.
    drop(listener);
    std::fs::remove_file(&socket).unwrap();
    std::fs::write(&socket, b"").unwrap();
    assert!(!broker_endpoint_present(&socket));

    std::fs::remove_file(&socket).unwrap();
    assert!(
        !broker_endpoint_present(&socket),
        "a removed endpoint leaves the broker unreachable"
    );
}

#[test]
fn bootstrap_broker_launches_only_serve_in_its_fixed_workspace() {
    let command = bootstrap_serve_command(Path::new("/opt/usagi"), Path::new("/repo"));
    assert_eq!(command.get_program(), "/opt/usagi");
    assert_eq!(command.get_args().collect::<Vec<_>>(), ["daemon", "serve"]);
    assert_eq!(command.get_current_dir(), Some(Path::new("/repo")));
}

#[test]
fn bootstrap_broker_address_is_fenced_by_workspace_and_executable() {
    let data = Path::new("/data");
    let first = bootstrap_broker_address(data, Path::new("/repo-a"), Path::new("/bin/usagi"));
    assert_eq!(
        first,
        bootstrap_broker_address(data, Path::new("/repo-a"), Path::new("/bin/usagi"))
    );
    assert_ne!(
        first,
        bootstrap_broker_address(data, Path::new("/repo-b"), Path::new("/bin/usagi"))
    );
    assert_ne!(
        first,
        bootstrap_broker_address(data, Path::new("/repo-a"), Path::new("/opt/usagi"))
    );
    assert_eq!(first.socket.parent(), Some(Path::new("/data/daemon")));
    assert_eq!(first.lock.parent(), Some(Path::new("/data/daemon")));
    assert!(first.socket.to_string_lossy().ends_with(".sock"));
    assert!(first.lock.to_string_lossy().ends_with(".lock"));
}

#[test]
fn cold_start_uses_the_running_handshakes_implicit_workspace_rule() {
    use usagi_core::infrastructure::ipc::{
        ClientWorkspace, ErrorCode, SideEffect, is_workspace_mismatch,
    };

    let directory = tempfile::tempdir_in("/tmp").unwrap();
    let daemon = directory.path().join("data/daemon");
    let plain = directory.path().join("plain");
    let repository = directory.path().join("repository");
    std::fs::create_dir_all(&plain).unwrap();
    std::fs::create_dir_all(repository.join(".git")).unwrap();
    let plain = plain.canonicalize().unwrap();
    let repository = repository.canonicalize().unwrap();
    let bound = |path: &Path| ClientWorkspace::Bound {
        root: paths::wire_workspace_root(path),
    };

    let refusal = cold_start_workspace(&daemon, &bound(&plain), None, None).unwrap_err();
    assert!(is_workspace_mismatch(&refusal));
    assert_eq!(refusal.code, ErrorCode::PermissionDenied);
    assert_eq!(refusal.side_effect, SideEffect::None);
    assert!(refusal.message.contains("repository root"));
    assert!(!plain.join(".usagi").exists());
    assert!(
        cold_start_workspace(
            &daemon,
            &ClientWorkspace::Bound {
                root: String::new(),
            },
            None,
            None,
        )
        .is_err()
    );

    assert_eq!(
        cold_start_workspace(&daemon, &bound(&repository), None, None).unwrap(),
        repository
    );
    let worktree = directory.path().join(".usagi/sessions/worker");
    std::fs::create_dir_all(worktree.join(".git")).unwrap();
    let worktree = worktree.canonicalize().unwrap();
    assert!(cold_start_workspace(&daemon, &bound(&worktree), None, None).is_err());

    let selected = ClientWorkspace::Selected {
        root: paths::wire_workspace_root(&plain),
    };
    assert_eq!(
        cold_start_workspace(&daemon, &selected, None, None).unwrap(),
        plain
    );
    assert_eq!(
        cold_start_workspace(&daemon, &ClientWorkspace::Unbound, Some(&plain), None).unwrap(),
        plain
    );
    let missing_opened = directory.path().join("missing-opened");
    let refusal = cold_start_workspace(
        &daemon,
        &ClientWorkspace::Unbound,
        Some(&missing_opened),
        None,
    )
    .unwrap_err();
    assert!(is_workspace_mismatch(&refusal));
    assert!(refusal.message.contains("does not resolve"));
    assert_eq!(
        cold_start_workspace(&daemon, &ClientWorkspace::Unbound, None, Some(&repository)).unwrap(),
        repository
    );
    assert!(cold_start_workspace(&daemon, &ClientWorkspace::Unbound, None, Some(&plain)).is_err());
    assert!(cold_start_workspace(&daemon, &ClientWorkspace::Unbound, None, None).is_err());

    workspace_state::resolve(&daemon, &plain).unwrap();
    let child = plain.join("nested");
    std::fs::create_dir(&child).unwrap();
    assert_eq!(
        cold_start_workspace(&daemon, &bound(&child), None, None).unwrap(),
        plain
    );
    let removed_child = plain.join("removed-session");
    assert_eq!(
        cold_start_workspace(&daemon, &bound(&removed_child), None, None).unwrap(),
        plain
    );

    std::fs::rename(&plain, directory.path().join("original")).unwrap();
    std::fs::create_dir_all(plain.join(".git")).unwrap();
    for workspace in [bound(&plain), bound(&child), selected] {
        let refusal = cold_start_workspace(&daemon, &workspace, None, None).unwrap_err();
        assert!(is_workspace_mismatch(&refusal));
        assert_eq!(refusal.side_effect, SideEffect::None);
        assert!(refusal.message.contains("Open → Ctrl-X"));
        assert!(refusal.message.contains("usagi clean --forget <PATH>"));
        assert!(!refusal.message.contains(".;"));
    }
    assert!(!plain.join(".usagi").exists());
}

#[test]
fn ordinary_daemon_start_does_not_use_a_workspace_fixed_broker() {
    assert!(run_broker_lifecycle_command(&CliDaemonCommand::Start).is_none());
}

/// One broker serving a throwaway workspace, plus everything a test needs to
/// address it and to know it finished.
struct BrokerFixture {
    workspace_dir: tempfile::TempDir,
    _data_parent: tempfile::TempDir,
    address: BootstrapBrokerAddress,
    server: std::thread::JoinHandle<std::io::Result<()>>,
}

fn start_broker(idle: BrokerIdlePolicy) -> BrokerFixture {
    let workspace_dir = tempfile::tempdir_in("/tmp").unwrap();
    let workspace = workspace_dir.path().canonicalize().unwrap();
    let data_parent = tempfile::tempdir_in("/tmp").unwrap();
    let data = data_parent.path().join("data");
    let exe = std::env::current_exe().unwrap().canonicalize().unwrap();
    let address = bootstrap_broker_address(&data, &workspace, &exe);
    let (server_data, server_workspace, server_exe) = (data, workspace, exe);
    let (finished_tx, finished_rx) = std::sync::mpsc::channel();
    let server = std::thread::spawn(move || {
        let result = serve_bootstrap_broker(&server_data, &server_workspace, &server_exe, idle);
        let _ = finished_tx.send(result.as_ref().err().map(ToString::to_string));
        result
    });
    for _ in 0..500 {
        if address.record.is_file()
            && std::os::unix::net::UnixStream::connect(&address.socket).is_ok()
        {
            return BrokerFixture {
                workspace_dir,
                _data_parent: data_parent,
                address,
                server,
            };
        }
        if let Ok(error) = finished_rx.try_recv() {
            panic!("broker failed before binding its socket: {error:?}");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("broker socket never became ready");
}

/// A broker that never retires is a process the operator cannot end: nothing
/// else stops it, and one accumulates per workspace and per executable path.
#[test]
fn a_stop_request_retires_the_broker_and_removes_its_endpoint() {
    let fixture = start_broker(BrokerIdlePolicy {
        timeout: Duration::from_secs(3600),
        poll: Duration::from_secs(3600),
    });
    let record: BootstrapBrokerRecord = json_file::read(&fixture.address.record).unwrap().unwrap();
    assert_eq!(record.pid, std::process::id());
    assert_eq!(
        record.process_start_identity,
        process_start_identity(record.pid).unwrap()
    );

    // Retirement is acknowledged, so a caller learns the endpoint is going
    // rather than having to infer it from a closed connection.
    request_bootstrap_broker(&fixture.address, BROKER_STOP).unwrap();

    fixture.server.join().unwrap().unwrap();
    assert!(!fixture.address.socket.exists());
    assert!(!fixture.address.record.exists());
    let replacement_lock = FileInstanceLock {
        path: fixture.address.lock.clone(),
        held: RefCell::new(None),
    };
    assert!(
        replacement_lock.acquire().unwrap(),
        "a retired broker still held its instance lock"
    );
    assert!(
        std::os::unix::net::UnixStream::connect(&fixture.address.socket).is_err(),
        "a retired broker still answered"
    );
    fixture.workspace_dir.close().unwrap();
}

/// A condition-variable notification is not durable, so this regression
/// repeatedly puts `stop` before the waiter. The state predicate must make
/// every wait return immediately even though no later notification exists.
#[test]
fn broker_stop_before_wait_cannot_lose_shutdown() {
    for _ in 0..128 {
        let activity = Arc::new(BrokerActivity::started());
        activity.stop();
        let waiter = Arc::clone(&activity);
        let (finished_tx, finished_rx) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            let _ = finished_tx.send(waiter.wait_for_poll(Duration::from_secs(3600)));
        });

        assert_eq!(
            finished_rx.recv_timeout(Duration::from_secs(1)).unwrap(),
            None
        );
        thread.join().unwrap();
    }
}

#[test]
fn poisoned_broker_activity_stops_the_idle_watch() {
    let activity = BrokerActivity::started();
    let poisoned = std::panic::catch_unwind(|| {
        let _state = activity.state.lock().unwrap();
        panic!("broker activity poison fixture");
    });
    assert!(poisoned.is_err());
    assert_eq!(activity.wait_for_poll(Duration::ZERO), None);
}

/// With no daemon to outlive and no request to serve, the broker is holding
/// a process open for a workspace nobody is using.
#[test]
fn an_unused_broker_retires_itself_once_nothing_needs_it() {
    let fixture = start_broker(BrokerIdlePolicy {
        timeout: Duration::ZERO,
        poll: Duration::from_millis(20),
    });

    // The idle watch reaches the broker through its own endpoint, so the
    // accept loop stays blocked until then and pays no polling latency.
    let started = Instant::now();
    fixture.server.join().unwrap().unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(30),
        "the idle watch did not retire an unused broker"
    );
    assert!(!fixture.address.socket.exists());
    fixture.workspace_dir.close().unwrap();
}

#[test]
fn an_idle_broker_client_cannot_block_the_next_request_forever() {
    let fixture = start_broker(BrokerIdlePolicy {
        timeout: Duration::from_secs(3600),
        poll: Duration::from_secs(3600),
    });
    let idle = std::os::unix::net::UnixStream::connect(&fixture.address.socket).unwrap();
    drop(std::os::unix::net::UnixStream::connect(&fixture.address.socket).unwrap());

    let started = Instant::now();
    request_bootstrap_broker(&fixture.address, BROKER_PING).unwrap();
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "an idle peer blocked the broker beyond its IO deadline"
    );
    drop(idle);

    fixture.workspace_dir.close().unwrap();
    let _ = request_bootstrap_broker(&fixture.address, BROKER_PING);
    fixture.server.join().unwrap().unwrap();
    assert!(!fixture.address.socket.exists());
}

#[test]
fn root_git_environment_overrides_untrusted_process_launch_configuration() {
    let mut spawn = SpawnProvision::new([], Vec::new());
    insert_root_git_environment(&mut spawn);
    let environment = spawn.compose_environment(&BTreeMap::from([
        ("GIT_CONFIG_COUNT".to_owned(), "0".to_owned()),
        ("GIT_PAGER".to_owned(), "touch PWNED".to_owned()),
        ("GIT_EXTERNAL_DIFF".to_owned(), "touch".to_owned()),
    ]));
    assert_eq!(environment["GIT_CONFIG_COUNT"], "10");
    assert_eq!(environment["GIT_CONFIG_KEY_0"], "core.fsmonitor");
    assert_eq!(environment["GIT_CONFIG_VALUE_0"], "false");
    assert_eq!(environment["GIT_CONFIG_KEY_1"], "core.hooksPath");
    assert_eq!(environment["GIT_CONFIG_VALUE_1"], "/dev/null");
    assert_eq!(environment["GIT_CONFIG_KEY_5"], "extensions.worktreeConfig");
    assert_eq!(environment["GIT_CONFIG_VALUE_5"], "false");
    assert_eq!(environment["GIT_CONFIG_KEY_6"], "gpg.program");
    assert_eq!(environment["GIT_CONFIG_VALUE_6"], "/dev/null");
    assert_eq!(environment["GIT_CONFIG_KEY_7"], "gpg.ssh.program");
    assert_eq!(environment["GIT_CONFIG_VALUE_7"], "/dev/null");
    assert_eq!(environment["GIT_CONFIG_KEY_8"], "gpg.x509.program");
    assert_eq!(environment["GIT_CONFIG_VALUE_8"], "/dev/null");
    assert_eq!(environment["GIT_CONFIG_KEY_9"], "gpg.openpgp.program");
    assert_eq!(environment["GIT_CONFIG_VALUE_9"], "/dev/null");
    assert_eq!(environment["GIT_PAGER"], "");
    assert_eq!(environment["GIT_EXTERNAL_DIFF"], "");
    assert_eq!(environment["GIT_OPTIONAL_LOCKS"], "0");
    assert_eq!(environment["GH_PAGER"], "");
    assert_eq!(environment["PAGER"], "");
    assert_eq!(environment["GH_BROWSER"], "");
    assert_eq!(environment["BROWSER"], "");
    assert_eq!(environment["GH_PROMPT_DISABLED"], "1");
}

#[test]
fn root_codex_uses_the_outer_boundary_without_nesting_the_native_sandbox() {
    let mut spawn = SpawnProvision::new([], Vec::new());
    spawn.set_sandbox_launcher(SandboxLauncher {
        program: "/opt/usagi/bin/usagi".to_owned(),
        prefix: vec!["claude-sandbox".to_owned(), "--".to_owned()],
    });
    insert_root_git_environment(&mut spawn);

    assert!(spawn.sandbox_launcher().is_some());
    let (program, argv) = provisioned_agent_command(
        "codex",
        &[
            "--sandbox".to_owned(),
            "danger-full-access".to_owned(),
            "--ask-for-approval".to_owned(),
            "never".to_owned(),
        ],
        &spawn,
    );
    assert_eq!(program, "/opt/usagi/bin/usagi");
    assert_eq!(
        argv,
        [
            "claude-sandbox",
            "--",
            "codex",
            "--sandbox",
            "danger-full-access",
            "--ask-for-approval",
            "never"
        ]
    );

    let environment = spawn.compose_environment(&BTreeMap::new());
    assert_eq!(environment["GIT_CONFIG_NOSYSTEM"], "1");
    assert_eq!(environment["GIT_CONFIG_GLOBAL"], "/dev/null");
    assert_eq!(environment["GIT_OPTIONAL_LOCKS"], "0");
}

#[cfg(unix)]
#[test]
fn codex_arg0_preflight_repairs_only_owned_provider_temp_directory_modes() {
    use std::os::unix::fs::{PermissionsExt as _, symlink};

    let state = tempfile::tempdir().unwrap();
    let arg0 = state.path().join("tmp/arg0");
    let stale_dir = arg0.join("codex-arg0-stale");
    let unrelated = arg0.join("other-temp");
    let target = arg0.join("target");
    std::fs::create_dir_all(&stale_dir).unwrap();
    std::fs::create_dir(&unrelated).unwrap();
    std::fs::create_dir(&target).unwrap();
    symlink(&target, arg0.join("codex-arg0-alias")).unwrap();
    std::fs::set_permissions(&stale_dir, std::fs::Permissions::from_mode(0o000)).unwrap();
    std::fs::set_permissions(&unrelated, std::fs::Permissions::from_mode(0o000)).unwrap();

    assert_eq!(repair_codex_arg0_permissions(state.path()).unwrap(), 1);
    assert_eq!(
        std::fs::symlink_metadata(&stale_dir)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o700
    );
    assert_eq!(
        std::fs::symlink_metadata(&unrelated)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o000
    );

    // Let TempDir clean up the intentionally untouched fixture.
    std::fs::set_permissions(&unrelated, std::fs::Permissions::from_mode(0o700)).unwrap();
}

#[cfg(unix)]
#[test]
fn codex_arg0_preflight_has_a_hard_scan_bound() {
    let state = tempfile::tempdir().unwrap();
    let arg0 = state.path().join("tmp/arg0");
    std::fs::create_dir_all(arg0.join("codex-arg0-first")).unwrap();
    std::fs::create_dir(arg0.join("codex-arg0-second")).unwrap();

    assert_eq!(
        repair_codex_arg0_permissions_with_limit(state.path(), 1)
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::InvalidData
    );
}

#[test]
fn root_git_common_dir_must_not_overlap_sandbox_writable_state() {
    std::fs::create_dir_all("target").unwrap();
    let safe = tempfile::tempdir_in("target").unwrap();
    assert_eq!(session_git_common_dir(safe.path()), Ok(None));
    std::fs::create_dir(safe.path().join(".git")).unwrap();
    assert_eq!(
        git_common_dir(safe.path()).unwrap(),
        safe.path().join(".git").canonicalize().unwrap()
    );
    assert_eq!(
        session_git_common_dir(safe.path()),
        Ok(Some(safe.path().join(".git").canonicalize().unwrap()))
    );
    assert!(
        validate_root_git_common_dir_policy(
            safe.path(),
            DefaultModel::Claude,
            Some(Path::new("/tmp")),
            None,
            None
        )
        .is_ok()
    );

    let linked = tempfile::tempdir_in("target").unwrap();
    let common = tempfile::tempdir_in("/tmp").unwrap();
    let git_dir = common.path().join("worktrees/linked");
    std::fs::create_dir_all(&git_dir).unwrap();
    std::fs::write(git_dir.join("commondir"), "../..\n").unwrap();
    std::fs::write(
        linked.path().join(".git"),
        format!("gitdir: {}\n", git_dir.display()),
    )
    .unwrap();
    assert_eq!(
        git_common_dir(linked.path()).unwrap(),
        common.path().canonicalize().unwrap()
    );
    assert_eq!(
        session_git_common_dir(linked.path()),
        Ok(Some(common.path().canonicalize().unwrap()))
    );
    assert!(
        validate_root_git_common_dir_policy(
            linked.path(),
            DefaultModel::Claude,
            Some(Path::new("/tmp")),
            None,
            None
        )
        .is_err()
    );

    let not_a_directory = tempfile::NamedTempFile::new_in("target").unwrap();
    assert_eq!(session_git_common_dir(not_a_directory.path()), Err(()));

    // The `$HOME` state root covered by this check is the launched agent's own
    // (`~/.codex` for Codex), so a Git common directory under it is refused for
    // that provider while every other provider's own root is unaffected.
    let home = tempfile::tempdir_in("target").unwrap();
    let state = home.path().join(".codex");
    std::fs::create_dir_all(state.join("worktrees/linked")).unwrap();
    let under_state = tempfile::tempdir_in("target").unwrap();
    std::fs::write(
        under_state.path().join(".git"),
        format!("gitdir: {}\n", state.join("worktrees/linked").display()),
    )
    .unwrap();
    std::fs::write(state.join("worktrees/linked/commondir"), "../..\n").unwrap();
    for (agent, allowed) in [
        (DefaultModel::OpenAi, false),
        (DefaultModel::Claude, true),
        (DefaultModel::Agy, true),
    ] {
        assert_eq!(
            validate_root_git_common_dir_policy(
                under_state.path(),
                agent,
                None,
                Some(&home.path().canonicalize().unwrap()),
                None,
            )
            .is_ok(),
            allowed,
            "{agent:?} must {} a Git common directory under ~/.codex",
            if allowed { "accept" } else { "refuse" }
        );
    }
}

#[test]
#[allow(clippy::too_many_lines)] // One Git authority contract, including every fail-closed edge.
fn session_git_policy_anchors_authority_to_the_registered_worktree() {
    std::fs::create_dir_all("target").unwrap();
    let fixture = tempfile::tempdir_in("target").unwrap();
    let common = fixture.path().join("repo/.git");
    let git_dir = common.join("worktrees/session");
    let worktree = fixture.path().join("repo/.usagi/sessions/session");
    for path in [
        &git_dir,
        &common.join("objects"),
        &common.join("refs/heads/usagi"),
        &common.join("logs/refs/heads/usagi"),
        &worktree,
    ] {
        std::fs::create_dir_all(path).unwrap();
    }
    std::fs::write(
        worktree.join(".git"),
        format!("gitdir: {}\n", git_dir.display()),
    )
    .unwrap();
    std::fs::write(git_dir.join("commondir"), "../..\n").unwrap();
    std::fs::write(
        git_dir.join("gitdir"),
        format!("{}\n", worktree.join(".git").display()),
    )
    .unwrap();

    let policy = session_git_policy(&fixture.path().join("repo"), &worktree)
        .unwrap()
        .unwrap();
    assert_eq!(
        policy.writable_roots,
        [
            git_dir.canonicalize().unwrap(),
            common.join("objects").canonicalize().unwrap(),
            common.join("refs/heads/usagi").canonicalize().unwrap(),
            common.join("logs/refs/heads/usagi").canonicalize().unwrap(),
            common
                .join("refs/heads/usagi-tmp/session")
                .canonicalize()
                .unwrap(),
            common
                .join("logs/refs/heads/usagi-tmp/session")
                .canonicalize()
                .unwrap(),
        ]
    );
    assert_eq!(
        policy.read_only_roots,
        [
            worktree.join(".git").canonicalize().unwrap(),
            git_dir.join("commondir").canonicalize().unwrap(),
            git_dir.join("gitdir").canonicalize().unwrap(),
        ]
    );
    assert!(
        !policy
            .writable_roots
            .contains(&common.canonicalize().unwrap())
    );
    assert!(
        !policy
            .writable_roots
            .contains(&common.join("refs/heads/main"))
    );
    assert!(!policy.writable_roots.contains(&common.join("config")));

    std::fs::remove_dir_all(common.join("refs")).unwrap();
    std::fs::remove_dir_all(common.join("logs")).unwrap();
    let recreated_policy = session_git_policy(&fixture.path().join("repo"), &worktree)
        .unwrap()
        .unwrap();
    assert_eq!(recreated_policy.writable_roots, policy.writable_roots);
    let prefix = common.join("refs/heads/usagi-tmp/session");
    std::fs::remove_dir(&prefix).unwrap();
    std::fs::write(&prefix, "occupied").unwrap();
    let occupied = session_git_policy(&fixture.path().join("repo"), &worktree)
        .unwrap()
        .unwrap();
    assert_eq!(occupied.writable_roots, policy.writable_roots[..4]);

    let standalone = tempfile::tempdir_in("target").unwrap();
    std::fs::create_dir(standalone.path().join(".git")).unwrap();
    assert!(
        session_git_policy(standalone.path(), standalone.path())
            .unwrap()
            .is_none(),
        "a standalone workspace needs no grant outside its writable root"
    );
    assert!(
        session_git_policy(&fixture.path().join("repo"), standalone.path()).is_err(),
        "a foreign standalone repository is not session authority"
    );

    let plain_workspace = tempfile::tempdir_in("target").unwrap();
    let plain_session = plain_workspace.path().join(".usagi/sessions/plain");
    std::fs::create_dir_all(&plain_session).unwrap();
    assert!(
        session_git_policy(plain_workspace.path(), &plain_session)
            .unwrap()
            .is_none()
    );

    let missing_marker = fixture.path().join("repo/.usagi/sessions/missing");
    std::fs::create_dir_all(&missing_marker).unwrap();
    assert!(
        session_git_policy(&fixture.path().join("repo"), &missing_marker).is_err(),
        "a Git workspace cannot silently admit a session without its marker"
    );
    let not_a_directory = fixture.path().join("repo/not-a-directory");
    std::fs::write(&not_a_directory, "fixture").unwrap();
    assert!(
        session_git_policy(&fixture.path().join("repo"), &not_a_directory).is_err(),
        "metadata errors other than absence remain admission failures"
    );

    let indirect = common.join("indirect/session");
    std::fs::create_dir_all(&indirect).unwrap();
    std::fs::write(indirect.join("commondir"), "../..\n").unwrap();
    std::fs::write(
        indirect.join("gitdir"),
        format!("{}\n", worktree.join(".git").display()),
    )
    .unwrap();
    std::fs::write(
        worktree.join(".git"),
        format!("gitdir: {}\n", indirect.display()),
    )
    .unwrap();
    assert!(
        session_git_policy(&fixture.path().join("repo"), &worktree).is_err(),
        "the private admin directory must be a direct worktrees child"
    );

    std::fs::write(
        worktree.join(".git"),
        format!("gitdir: {}\n", git_dir.display()),
    )
    .unwrap();
    std::fs::write(
        git_dir.join("gitdir"),
        format!("{}\n", standalone.path().join(".git").display()),
    )
    .unwrap();
    assert!(
        session_git_policy(&fixture.path().join("repo"), &worktree).is_err(),
        "the private admin backlink must name the selected marker"
    );

    let foreign = fixture.path().join("foreign/.git/worktrees/session");
    std::fs::create_dir_all(&foreign).unwrap();
    std::fs::write(foreign.join("commondir"), "../..\n").unwrap();
    std::fs::write(
        foreign.join("gitdir"),
        format!("{}\n", worktree.join(".git").display()),
    )
    .unwrap();
    std::fs::write(
        worktree.join(".git"),
        format!("gitdir: {}\n", foreign.display()),
    )
    .unwrap();
    assert!(session_git_policy(&fixture.path().join("repo"), &worktree).is_err());
}

/// Lay out one child repository of a Multi-Repo workspace together with the
/// linked worktree a session holds for it, returning `(common, admin, worktree)`.
fn multi_repo_session_worktree(
    workspace: &Path,
    session: &Path,
    relative: &str,
) -> (PathBuf, PathBuf, PathBuf) {
    let common = workspace.join(relative).join(".git");
    let git_dir = common.join("worktrees").join("session");
    let worktree = session.join(relative);
    for path in [&git_dir, &common.join("objects"), &worktree] {
        std::fs::create_dir_all(path).unwrap();
    }
    std::fs::write(
        worktree.join(".git"),
        format!("gitdir: {}\n", git_dir.display()),
    )
    .unwrap();
    std::fs::write(git_dir.join("commondir"), "../..\n").unwrap();
    std::fs::write(
        git_dir.join("gitdir"),
        format!("{}\n", worktree.join(".git").display()),
    )
    .unwrap();
    (common, git_dir, worktree)
}

#[test]
#[allow(clippy::too_many_lines)] // One Multi-Repo grant contract, including every fail-closed edge.
fn session_git_policy_grants_every_child_repository_of_a_multi_repo_session() {
    std::fs::create_dir_all("target").unwrap();
    let fixture = tempfile::tempdir_in("target").unwrap();
    let workspace = fixture.path().join("workspace");
    let session = workspace.join(".usagi/sessions/session");
    let (core_common, core_admin, core_worktree) =
        multi_repo_session_worktree(&workspace, &session, "core");
    let (infra_common, infra_admin, infra_worktree) =
        multi_repo_session_worktree(&workspace, &session, "group/infra");
    // A repository cloned after the session was created has no worktree in it.
    std::fs::create_dir_all(workspace.join("late/.git")).unwrap();
    std::fs::create_dir_all(session.join("late")).unwrap();
    std::fs::write(workspace.join("README.md"), "plain file").unwrap();

    let policy = session_git_policy(&workspace, &session).unwrap().unwrap();
    let grant = |common: &Path, admin: &Path| {
        [
            admin.canonicalize().unwrap(),
            common.join("objects").canonicalize().unwrap(),
            common.join("refs/heads/usagi").canonicalize().unwrap(),
            common.join("logs/refs/heads/usagi").canonicalize().unwrap(),
            common
                .join("refs/heads/usagi-tmp/session")
                .canonicalize()
                .unwrap(),
            common
                .join("logs/refs/heads/usagi-tmp/session")
                .canonicalize()
                .unwrap(),
        ]
    };
    assert_eq!(
        policy.writable_roots,
        [
            grant(&core_common, &core_admin),
            grant(&infra_common, &infra_admin)
        ]
        .concat()
    );
    let pointers = |admin: &Path, worktree: &Path| {
        [
            worktree.join(".git").canonicalize().unwrap(),
            admin.join("commondir").canonicalize().unwrap(),
            admin.join("gitdir").canonicalize().unwrap(),
        ]
    };
    assert_eq!(
        policy.read_only_roots,
        [
            pointers(&core_admin, &core_worktree),
            pointers(&infra_admin, &infra_worktree)
        ]
        .concat()
    );
    for common in [&core_common, &infra_common] {
        assert!(
            !policy
                .writable_roots
                .contains(&common.canonicalize().unwrap())
        );
    }
    assert!(
        !policy
            .writable_roots
            .iter()
            .any(|root| root.starts_with(workspace.join("late").canonicalize().unwrap())),
        "a repository without a session worktree contributes no authority"
    );

    // The session tree is agent-writable, so a marker that names another
    // repository's admin directory is refused instead of followed.
    std::fs::write(
        core_worktree.join(".git"),
        format!("gitdir: {}\n", infra_admin.display()),
    )
    .unwrap();
    assert!(session_git_policy(&workspace, &session).is_err());

    // A standalone repository planted at one repository path contributes no
    // grant and leaves the other repository's grant intact.
    std::fs::remove_file(core_worktree.join(".git")).unwrap();
    std::fs::create_dir(core_worktree.join(".git")).unwrap();
    assert_eq!(
        session_git_policy(&workspace, &session)
            .unwrap()
            .unwrap()
            .writable_roots,
        grant(&infra_common, &infra_admin)
    );
    std::fs::remove_dir(core_worktree.join(".git")).unwrap();

    // A symlinked marker is refused rather than followed.
    std::os::unix::fs::symlink(infra_worktree.join(".git"), core_worktree.join(".git")).unwrap();
    assert!(session_git_policy(&workspace, &session).is_err());

    // A symlinked path component aliases another linked worktree of the same
    // repository: every pointer check would pass for that worktree, so the
    // alias itself is refused. Both a direct child and an intermediate
    // component of the repository path are covered.
    std::fs::remove_dir_all(&core_worktree).unwrap();
    let elsewhere = fixture.path().join("elsewhere");
    for (relative, admin, worktree, swapped) in [
        ("core", &core_admin, &core_worktree, session.join("core")),
        (
            "group/infra",
            &infra_admin,
            &infra_worktree,
            session.join("group"),
        ),
    ] {
        let alias = elsewhere.join(relative);
        std::fs::create_dir_all(&alias).unwrap();
        std::fs::write(alias.join(".git"), format!("gitdir: {}\n", admin.display())).unwrap();
        std::fs::write(
            admin.join("gitdir"),
            format!("{}\n", alias.join(".git").display()),
        )
        .unwrap();
        let aliased_parent = elsewhere.join(swapped.strip_prefix(&session).unwrap());
        if swapped.exists() {
            std::fs::remove_dir_all(&swapped).unwrap();
        }
        std::os::unix::fs::symlink(&aliased_parent, &swapped).unwrap();
        assert!(worktree.join(".git").is_file());
        assert!(
            session_git_policy(&workspace, &session).is_err(),
            "{relative} reached through a symlink must not be granted"
        );
        std::fs::remove_file(&swapped).unwrap();
    }

    // A standalone repository planted in the session, repositories without a
    // session worktree, and a workspace without any repository need no grant
    // outside the session root.
    std::fs::create_dir_all(core_worktree.join(".git")).unwrap();
    assert!(session_git_policy(&workspace, &session).unwrap().is_none());
    let plain = fixture.path().join("plain");
    let plain_session = plain.join(".usagi/sessions/session");
    std::fs::create_dir_all(&plain_session).unwrap();
    assert!(
        session_git_policy(&plain, &plain_session)
            .unwrap()
            .is_none()
    );
}

#[test]
fn a_session_claude_is_confined_to_its_worktree_and_gets_the_guard_hook() {
    let usagi = Path::new("/opt/usagi/bin/usagi");
    let context = provision_context(Some(SessionId::new()));
    let mode = sandbox_mode(&context);
    assert_eq!(mode, SandboxMode::Session);

    let roots = claude_writable_roots(mode, Path::new("/repo/.usagi/sessions/work"));
    assert_eq!(roots, [PathBuf::from("/repo/.usagi/sessions/work")]);

    let launcher = claude_sandbox_launcher(
        usagi,
        mode,
        DefaultModel::Claude,
        Path::new("/repo"),
        &SandboxLauncherPaths::default(),
        &roots,
        &[],
    )
    .unwrap();
    assert_eq!(launcher.program, "/opt/usagi/bin/usagi");
    assert_eq!(
        launcher.prefix,
        [
            "claude-sandbox",
            "--mode",
            "session",
            // Which provider's `$HOME` state the launcher grants is decided by
            // the provider, not read off the program.
            "--agent",
            "claude",
            "--protected-root",
            "/repo",
            "--writable-root",
            "/repo/.usagi/sessions/work",
            "--",
        ]
    );

    // A session launch carries the same universal policy paths a root
    // coordinator does. Withholding them does not confine the agent to its
    // worktree — it leaves Claude Code unable to create its fixed
    // `/tmp/claude-<uid>` scratchpad on every tool call, and restarts it
    // against an empty `~/.claude` (first-run flow, no settings, no
    // permission mode) on every launch.
    let universal = claude_sandbox_launcher(
        usagi,
        mode,
        DefaultModel::Claude,
        Path::new("/repo"),
        &SandboxLauncherPaths {
            backend: Some(Path::new("/usr/bin/sandbox-exec")),
            tmpdir: Some(Path::new("/tmp/user")),
            home: Some(Path::new("/home/dev")),
            cache_dir: Some(Path::new("/cache")),
            deny_read_root: None,
        },
        &roots,
        &[],
    )
    .unwrap();
    assert_eq!(
        universal.prefix,
        [
            "claude-sandbox",
            "--mode",
            "session",
            "--agent",
            "claude",
            "--protected-root",
            "/repo",
            "--backend",
            "/usr/bin/sandbox-exec",
            "--tmpdir",
            "/tmp/user",
            "--cache-dir",
            "/cache",
            "--home",
            "/home/dev",
            "--writable-root",
            "/repo/.usagi/sessions/work",
            "--",
        ]
    );

    let arguments = claude_settings_arguments(usagi, None).unwrap();
    assert_eq!(arguments[0], "--settings");
    let settings: serde_json::Value = serde_json::from_str(&arguments[1]).unwrap();
    let pre_tool_use = settings["hooks"]["PreToolUse"][0]["hooks"]
        .as_array()
        .unwrap();
    assert_eq!(
        pre_tool_use[1]["args"],
        serde_json::json!(["guard-workspace"])
    );
    assert_eq!(
        settings["hooks"]["SessionStart"][0]["hooks"][0]["args"],
        serde_json::json!(["agent-phase", "ready"])
    );
}

#[test]
fn root_policy_accepts_the_per_user_cache_root() {
    // macOS の Keychain 検索は per-user の MDS cache を更新する。root sandbox がここへ
    // 書けないと agent CLI は Keychain の credential を読めず、古い file 側 credential へ
    // fallback して 401 で起動できない。launcher へは cache root を渡し、writable にする
    // subpath（`<cache>/mds`）は core の純粋な決定部が決める。
    let usagi = Path::new("/opt/usagi/bin/usagi");
    let launcher = claude_sandbox_launcher(
        usagi,
        SandboxMode::Root,
        DefaultModel::Claude,
        Path::new("/repo"),
        &SandboxLauncherPaths {
            cache_dir: Some(Path::new("/private/var/folders/ab/cd/C")),
            ..SandboxLauncherPaths::default()
        },
        &[],
        &[],
    )
    .unwrap();
    assert!(
        launcher
            .prefix
            .windows(2)
            .any(|pair| pair[0] == "--cache-dir" && pair[1] == "/private/var/folders/ab/cd/C"),
        "{:?}",
        launcher.prefix
    );

    // daemon 側の gate も cache root を writable root と同じ規則で検証する。
    std::fs::create_dir_all("target").unwrap();
    let workspace = tempfile::tempdir_in("target").unwrap();
    std::fs::create_dir(workspace.path().join(".git")).unwrap();
    let cache = tempfile::tempdir_in("target").unwrap();
    let backend_dir = tempfile::tempdir().unwrap();
    let backend = backend_dir.path().join("backend");
    std::fs::write(&backend, "fixture").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&backend, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let backend = backend.canonicalize().unwrap();
    let workspace_root = workspace.path().canonicalize().unwrap();
    let cache_root = cache.path().canonicalize().unwrap();
    let validate = |cache_dir: Option<&Path>| {
        validate_claude_sandbox_policy(&SandboxPolicyInputs {
            mode: SandboxMode::Root,
            agent: DefaultModel::Claude,
            workspace_root: &workspace_root,
            launch_roots: &[],
            tmpdir: None,
            home: None,
            cache_dir,
            backend: Some(&backend),
            passthrough: false,
            read_only_roots: &[],
        })
    };
    assert_eq!(validate(Some(&cache_root)), Ok(()));
    // 判定の対象は grant する `<cache>/mds` である。workspace がその中にある構成だけを
    // 拒否し、workspace の単なる兄弟（`<cache>/…`）は grant と重ならないので通す。
    let overlapping = tempfile::tempdir_in("target").unwrap();
    let overlapping_root = overlapping.path().canonicalize().unwrap();
    let nested_workspace = claude_sandbox::macos_mds_cache_root(&overlapping_root).join("repo");
    std::fs::create_dir_all(nested_workspace.join(".git")).unwrap();
    assert_eq!(
        validate_claude_sandbox_policy(&SandboxPolicyInputs {
            mode: SandboxMode::Root,
            agent: DefaultModel::Claude,
            workspace_root: &nested_workspace,
            launch_roots: &[],
            tmpdir: None,
            home: None,
            cache_dir: Some(&overlapping_root),
            backend: Some(&backend),
            passthrough: false,
            read_only_roots: &[],
        }),
        Err(ClaudeSandboxPolicyError::ProtectedWorkspaceAncestor)
    );
    // cache root 自体は実在しなければならない（grant の親を所有者ごと確かめる）。
    assert_eq!(
        validate(Some(&cache_root.join("missing"))),
        Err(ClaudeSandboxPolicyError::InvalidWritableRoot)
    );
}

#[cfg(target_os = "macos")]
#[test]
fn the_macos_cache_root_resolves_to_an_owned_canonical_directory() {
    // bootstrap が実際に確定できることを実 platform で確かめる。ここが None のままだと
    // root sandbox は per-user MDS cache を許可できず、Keychain 検索が壊れる。
    let cache = resolve_sandbox_cache_dir().unwrap();
    assert!(cache.is_absolute() && cache.is_dir());
    assert_eq!(validate_owned_directory(&cache), Ok(()));
}

#[test]
fn session_sandbox_policy_rejects_root_workspace_ancestors_and_symlink_aliases() {
    let workspace = tempfile::tempdir().unwrap();
    let owned = tempfile::tempdir().unwrap();
    let backend_dir = tempfile::tempdir().unwrap();
    let backend = backend_dir.path().join("backend");
    std::fs::write(&backend, "fixture").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&backend, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let backend = backend.canonicalize().unwrap();
    let workspace_root = workspace.path().canonicalize().unwrap();
    let owned_root = owned.path().canonicalize().unwrap();
    let validate = |roots: &[PathBuf], tmpdir: Option<&Path>| {
        validate_claude_sandbox_policy(&SandboxPolicyInputs {
            mode: SandboxMode::Session,
            agent: DefaultModel::Claude,
            workspace_root: &workspace_root,
            launch_roots: roots,
            tmpdir,
            home: None,
            cache_dir: None,
            backend: Some(&backend),
            passthrough: false,
            read_only_roots: &[],
        })
    };

    assert_eq!(
        validate(&[PathBuf::from("/")], None),
        Err(ClaudeSandboxPolicyError::InvalidWritableRoot)
    );
    assert_eq!(
        validate(std::slice::from_ref(&workspace_root), None),
        Err(ClaudeSandboxPolicyError::ProtectedWorkspaceAncestor)
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let alias = owned_root.with_extension("alias");
        symlink(&owned_root, &alias).unwrap();
        assert_eq!(
            validate(&[], Some(&alias)),
            Err(ClaudeSandboxPolicyError::InvalidWritableRoot)
        );
        std::fs::remove_file(alias).unwrap();
    }
}

#[test]
fn root_sandbox_policy_checks_the_state_root_of_the_agent_it_launches() {
    // The launcher grants the state directory of the CLI it execs, so the daemon
    // checks that same directory against the protected workspace. A workspace
    // living inside `~/.codex` is refused for Codex, accepted for a provider whose
    // state is elsewhere, and unaffected by a program usagi does not launch.
    let backend_dir = tempfile::tempdir_in("/tmp").unwrap();
    let backend = backend_dir.path().join("backend");
    std::fs::write(&backend, "fixture").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&backend, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let backend = backend.canonicalize().unwrap();
    // The fixture home stays outside `/tmp`, which a root launch may write in its
    // own right: a Git common directory under it is refused for every provider.
    std::fs::create_dir_all("target").unwrap();
    let home = tempfile::tempdir_in("target").unwrap();
    let home = home.path().canonicalize().unwrap();
    let workspace_root = home.join(".codex/repo");
    std::fs::create_dir_all(workspace_root.join(".git")).unwrap();

    for (agent, expected) in [
        (
            DefaultModel::OpenAi,
            Err(ClaudeSandboxPolicyError::ProtectedWorkspaceAncestor),
        ),
        (DefaultModel::Claude, Ok(())),
        (DefaultModel::Agy, Ok(())),
    ] {
        assert_eq!(
            validate_claude_sandbox_policy(&SandboxPolicyInputs {
                mode: SandboxMode::Root,
                agent,
                workspace_root: &workspace_root,
                launch_roots: &[],
                tmpdir: None,
                home: Some(&home),
                cache_dir: None,
                backend: Some(&backend),
                passthrough: false,
                read_only_roots: &[],
            }),
            expected,
            "{agent:?} state root against a workspace inside ~/.codex"
        );
    }

    // This gate exists to mirror the grant the launcher will actually hand
    // out, and that grant is keyed by provider: each provider is refused only
    // for a workspace inside the directory it is about to make writable.
    for (state, refused) in [
        (".claude", DefaultModel::Claude),
        (".codex", DefaultModel::OpenAi),
    ] {
        let shared_workspace = home.join(state).join("repo");
        std::fs::create_dir_all(shared_workspace.join(".git")).unwrap();
        for agent in [DefaultModel::Claude, DefaultModel::OpenAi] {
            assert_eq!(
                validate_claude_sandbox_policy(&SandboxPolicyInputs {
                    mode: SandboxMode::Root,
                    agent,
                    workspace_root: &shared_workspace,
                    launch_roots: &[],
                    tmpdir: None,
                    home: Some(&home),
                    cache_dir: None,
                    backend: Some(&backend),
                    passthrough: false,
                    read_only_roots: &[],
                }),
                if agent == refused {
                    Err(ClaudeSandboxPolicyError::ProtectedWorkspaceAncestor)
                } else {
                    Ok(())
                },
                "{agent:?} against a workspace inside ~/{state}"
            );
        }
    }

    let prefix_workspace = home.join(".claude.json-repository");
    std::fs::create_dir_all(prefix_workspace.join(".git")).unwrap();
    for mode in [SandboxMode::Session, SandboxMode::Root] {
        assert_eq!(
            validate_claude_sandbox_policy(&SandboxPolicyInputs {
                mode,
                agent: DefaultModel::Claude,
                workspace_root: &prefix_workspace,
                launch_roots: &[],
                tmpdir: None,
                home: Some(&home),
                cache_dir: None,
                backend: Some(&backend),
                passthrough: false,
                read_only_roots: &[],
            }),
            Err(ClaudeSandboxPolicyError::ProtectedWorkspaceAncestor),
            "the lexical ~/.claude.json* grant must not cover a repository"
        );
    }

    #[cfg(unix)]
    {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt as _;

        let non_utf8 = PathBuf::from(OsString::from_vec(vec![b'/', 0xff]));
        assert!(lexical_prefix_overlaps_path(&non_utf8, &workspace_root));
    }
}

#[test]
fn a_root_claude_keeps_the_repository_read_only_and_gets_the_guard_hook() {
    let usagi = Path::new("/opt/usagi/bin/usagi");
    let mode = sandbox_mode(&provision_context(None));
    assert_eq!(mode, SandboxMode::Root);

    // A root launch's cwd and daemon data stay read-only; bootstrap uses the broker.
    let roots = claude_writable_roots(mode, Path::new("/repo"));
    assert_eq!(roots, [] as [std::path::PathBuf; 0]);
    let launcher = claude_sandbox_launcher(
        usagi,
        mode,
        DefaultModel::Claude,
        Path::new("/repo"),
        &SandboxLauncherPaths::default(),
        &roots,
        &[],
    )
    .unwrap();
    assert_eq!(&launcher.prefix[..3], ["claude-sandbox", "--mode", "root"]);
    assert_eq!(launcher.prefix.last().unwrap(), "--");

    let arguments = claude_settings_arguments(usagi, None).unwrap();
    let settings: serde_json::Value = serde_json::from_str(&arguments[1]).unwrap();
    assert_eq!(
        settings["hooks"]["PreToolUse"][0]["hooks"][1]["args"],
        serde_json::json!(["guard-workspace"])
    );
    // Lifecycle phase reporting stays wired for a root coordinator.
    assert_eq!(
        settings["hooks"]["PreToolUse"][0]["hooks"][0]["args"],
        serde_json::json!(["agent-phase", "running"])
    );
}

#[derive(Clone)]
struct TestTerminalScope {
    scope: TerminalLaunchScope,
    working_directory: PathBuf,
}

impl TerminalScopeResolver for TestTerminalScope {
    fn resolve_available_scope(
        &self,
        scope: &TerminalLaunchScope,
    ) -> Result<ResolvedTerminalScope, TerminalScopeResolveError> {
        (scope == &self.scope)
            .then(|| ResolvedTerminalScope {
                scope: self.scope.clone(),
                working_directory: self.working_directory.clone(),
            })
            .ok_or(TerminalScopeResolveError::Unavailable)
    }
}

#[derive(Default)]
struct TestTerminalStore;

impl TerminalStore for TestTerminalStore {
    fn save(
        &mut self,
        _: TerminalStoreSnapshot,
    ) -> Result<(), usagi_daemon::usecase::resources::StoreError> {
        Ok(())
    }
}

#[derive(Debug, Default, PartialEq, Eq)]
struct RestartEffects {
    spawns: usize,
    selections: usize,
    resizes: usize,
    writes: usize,
}

struct RestartPty(Arc<Mutex<RestartEffects>>);

impl GenericPtySpawner for RestartPty {
    fn spawn(
        &mut self,
        _: &usagi_core::domain::terminal_launch::ResolvedTerminalLaunch,
        _: &TerminalRef,
        _: Geometry,
    ) -> Result<ProcessIdentity, SpawnFailure> {
        self.0.lock().unwrap().spawns += 1;
        Ok(ProcessIdentity {
            pid: 7,
            start_identity: "restart-test".to_owned(),
            process_group: 7,
        })
    }
}

impl PtyWriter for RestartPty {
    fn select_terminal(&mut self, _: &TerminalRef) {
        self.0.lock().unwrap().selections += 1;
    }

    fn resize(&mut self, _: &TerminalRef, _: Geometry) -> Result<(), PtyWriteError> {
        self.0.lock().unwrap().resizes += 1;
        Ok(())
    }

    fn write_all(&mut self, _: &[u8]) -> Result<(), PtyWriteError> {
        self.0.lock().unwrap().writes += 1;
        Ok(())
    }
}

#[test]
fn generic_pty_reports_child_exit_after_the_shell_exits() {
    let directory = tempfile::tempdir().unwrap();
    let terminal = TerminalRef {
        daemon_generation: DaemonGeneration::new(),
        terminal_id: TerminalId::new(),
        workspace_id: WorkspaceId::new(),
        session_id: Some(SessionId::new()),
        worktree_id: WorktreeId::new(),
    };
    let request = TerminalLaunchRequest {
        profile_id: TerminalProfileId::new("login-shell").unwrap(),
        scope: TerminalLaunchScope {
            workspace_id: terminal.workspace_id,
            session_id: terminal.session_id,
            worktree_id: terminal.worktree_id,
        },
    };
    let launch = TrustedLoginShell {
        workspaces: None,
        profile: LoginShellProfile::new(BTreeMap::new(), directory.path().to_path_buf()),
        environment: None,
        workspace_root: PathBuf::new(),
    }
    .resolve(&request)
    .unwrap();
    let metrics = Arc::new(TerminalPipelineMetrics::default());
    let shutdown = Arc::new(ShutdownRequest::new());
    let (mut pty, observations) = DaemonPty::new(
        metrics,
        Arc::new(SpawnedChildren::default()),
        Arc::clone(&shutdown),
    );

    // A selection made before registration must not reach another generation
    // that later appears under the same terminal ID.
    let previous = TerminalRef {
        daemon_generation: DaemonGeneration::new(),
        ..terminal.clone()
    };
    pty.select_terminal(&previous);
    pty.spawn(&launch, &terminal, Geometry { cols: 80, rows: 24 })
        .unwrap();
    let stale_write = pty.write_all(b":\n");
    pty.resize(&terminal, Geometry { cols: 91, rows: 37 })
        .unwrap();
    pty.select_terminal(&terminal);
    pty.write_all(b"exit\n").unwrap();

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match observations.recv_timeout(remaining).unwrap() {
            PtyObservation::Output(_, _) => {}
            PtyObservation::Exited(exited, status, _) => {
                assert_eq!(exited, terminal);
                assert_eq!(status, 0);
                break;
            }
            PtyObservation::Shutdown => panic!("unexpected observer shutdown"),
        }
    }
    assert!(!shutdown.is_requested());
    assert_eq!(stale_write, Err(PtyWriteError { applied_prefix: 0 }));
    assert!(pty.release(&terminal));
    assert!(!pty.release(&terminal));
    assert_eq!(
        pty.write_all(b"after exit"),
        Err(PtyWriteError { applied_prefix: 0 })
    );
}

/// A wall clock the idle-close test moves by hand.
struct IdleCloseClock(Arc<std::sync::atomic::AtomicI64>);

impl usagi_core::domain::clock::WallClock for IdleCloseClock {
    fn now(&self) -> chrono::DateTime<chrono::Utc> {
        chrono::DateTime::from_timestamp_millis(self.0.load(Ordering::SeqCst)).unwrap()
    }
}

/// Types one line into a real generic terminal the way a client does, then
/// leaves it, so the terminal is not held open by an attachment.
fn type_into_generic_terminal<R, S, Q>(
    runtime: &mut GenericTerminalRuntime<R, S, DaemonPty, Q>,
    terminal: &TerminalRef,
    line: &str,
) where
    GenericTerminalRuntime<R, S, DaemonPty, Q>: TerminalOwner,
{
    let connection = ConnectionId::new();
    let client = ClientId::new();
    let mut request = |action, request: TerminalRequest| {
        request_terminal_json(
            &mut *runtime,
            connection,
            client,
            RequestId::new(),
            action,
            serde_json::to_value(request).unwrap(),
            SnapshotWire::RawTail,
        )
        .unwrap()
    };
    let subscription = request(
        TerminalAction::Attach,
        TerminalRequest::Attach {
            terminal: terminal.clone(),
            geometry: None,
        },
    )["subscription"]
        .as_u64()
        .unwrap();
    request(
        TerminalAction::Input,
        TerminalRequest::Input {
            terminal: terminal.clone(),
            subscription,
            input_seq: 0,
            input_operation: None,
            bytes: line.as_bytes().to_vec(),
        },
    );
    request(
        TerminalAction::Detach,
        TerminalRequest::Detach {
            terminal: terminal.clone(),
            subscription,
        },
    );
}

/// Drains real PTY output until `terminal` has printed `needle`.
fn wait_for_generic_terminal_output(
    observations: &Receiver<PtyObservation>,
    terminal: &TerminalRef,
    needle: &str,
) {
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut output = String::new();
    while !output.contains(needle) {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match observations.recv_timeout(remaining) {
            Ok(PtyObservation::Output(from, bytes)) if from == *terminal => {
                output.push_str(&String::from_utf8_lossy(&bytes));
            }
            Ok(_) => {}
            Err(error) => panic!("terminal never printed {needle:?} ({error}): {output:?}"),
        }
    }
}

#[test]
#[allow(clippy::too_many_lines)] // One real-PTY scenario: two shells, one job, the passes between.
fn the_idle_pass_closes_a_real_shell_at_its_prompt_but_not_one_with_a_background_job() {
    let directory = tempfile::tempdir().unwrap();
    let scope = TerminalLaunchScope {
        workspace_id: WorkspaceId::new(),
        session_id: Some(SessionId::new()),
        worktree_id: WorktreeId::new(),
    };
    let (pty, observations) = DaemonPty::new(
        Arc::new(TerminalPipelineMetrics::default()),
        Arc::new(SpawnedChildren::default()),
        Arc::new(ShutdownRequest::new()),
    );
    let now = Arc::new(std::sync::atomic::AtomicI64::new(1_000_000_000_000));
    let mut runtime = GenericTerminalRuntime::from_snapshot_with_retention(
        DaemonGeneration::new(),
        TrustedLoginShell {
            workspaces: None,
            profile: LoginShellProfile::new(BTreeMap::new(), directory.path().to_path_buf()),
            environment: None,
            workspace_root: PathBuf::new(),
        },
        TestTerminalStore,
        pty,
        TestTerminalScope {
            scope: scope.clone(),
            working_directory: directory.path().to_path_buf(),
        },
        TerminalStoreSnapshot::default(),
        usagi_daemon::usecase::terminal_retention_ipc::SharedTerminalRetention::with_budget_and_clock(
            usagi_core::domain::terminal_retention::RetentionBudget::default(),
            Arc::new(IdleCloseClock(Arc::clone(&now))),
        ),
    )
    .unwrap();
    let mut launch = || -> TerminalRef {
        serde_json::from_value(
            request_terminal_json(
                &mut runtime,
                ConnectionId::new(),
                ClientId::new(),
                RequestId::new(),
                TerminalAction::Launch,
                serde_json::to_value(TerminalRequest::Launch {
                    intent: TerminalLaunchIntent {
                        request: TerminalLaunchRequest {
                            profile_id: TerminalProfileId::new("login-shell").unwrap(),
                            scope: scope.clone(),
                        },
                        geometry: TerminalGeometry { cols: 80, rows: 24 },
                        launch_operation: None,
                    },
                })
                .unwrap(),
                SnapshotWire::RawTail,
            )
            .unwrap()["terminal"]
                .clone(),
        )
        .unwrap()
    };
    let plain = launch();
    let busy = launch();

    // The quotes keep the terminal's echo of the typed line from matching: only
    // the shell's own `echo`, which runs after the job was started, prints the
    // needle.
    type_into_generic_terminal(&mut runtime, &busy, "/bin/sleep 300 & echo bg-\"ready\"\n");
    wait_for_generic_terminal_output(&observations, &busy, "bg-ready");

    // Each pass counts ten minutes against a one-hour threshold. A pass that
    // meets a shell still starting up finds a foreground job and starts its
    // count again, so the wait is on the close itself, not on a pass count.
    let threshold = Duration::from_hours(1);
    let mut pass = |runtime: &mut GenericTerminalRuntime<_, _, _, _>| {
        now.fetch_add(600_000, Ordering::SeqCst);
        let report = runtime.close_idle_terminals(Some(threshold));
        assert_eq!(report.deferred, 0);
        report
            .closed
            .into_iter()
            .map(|closed| closed.terminal)
            .collect::<Vec<_>>()
    };
    let close_within = |runtime: &mut GenericTerminalRuntime<_, _, _, _>,
                        pass: &mut dyn FnMut(
        &mut GenericTerminalRuntime<_, _, _, _>,
    ) -> Vec<TerminalRef>| {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let closed = pass(runtime);
            if !closed.is_empty() {
                return closed;
            }
            assert!(Instant::now() < deadline, "no idle terminal was closed");
            std::thread::sleep(Duration::from_millis(10));
        }
    };

    // The shell at its prompt is the only one closed, however many thresholds
    // the one with the job sits through.
    assert_eq!(close_within(&mut runtime, &mut pass), vec![plain.clone()]);
    for _ in 0..24 {
        assert_eq!(pass(&mut runtime), Vec::new());
    }
    assert_eq!(
        runtime.retirement_blocker_count_in_workspace(busy.workspace_id),
        1
    );

    // The job was the only thing protecting it: once the job is gone and
    // reaped, the same shell is closed, which also ends the child. (`%1`, not
    // `$!`: an interactive bash reads `!;` as a history event.)
    type_into_generic_terminal(&mut runtime, &busy, "kill %1; wait; echo bg-\"gone\"\n");
    wait_for_generic_terminal_output(&observations, &busy, "bg-gone");
    assert_eq!(close_within(&mut runtime, &mut pass), vec![busy.clone()]);
    assert_eq!(
        runtime.retirement_blocker_count_in_workspace(busy.workspace_id),
        0
    );

    // Both watchers saw their PTY end and their child reaped: the observation
    // channel closes only when the last of them returns, so no thread and no
    // process outlives the test.
    drop(runtime);
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match observations.recv_timeout(remaining) {
            Ok(_) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            Err(error) => panic!("PTY watchers did not finish: {error}"),
        }
    }
}

#[test]
fn full_pty_observation_queue_backpressures_without_reordering() {
    let metrics = Arc::new(TerminalPipelineMetrics::default());
    let terminal = TerminalRef {
        daemon_generation: DaemonGeneration::new(),
        terminal_id: TerminalId::new(),
        workspace_id: WorkspaceId::new(),
        session_id: Some(SessionId::new()),
        worktree_id: WorktreeId::new(),
    };
    let (sender, receiver) = mpsc::sync_channel(1);
    send_pty_observation(
        &sender,
        PtyObservation::Output(terminal.clone(), vec![1]),
        1,
        &metrics,
    )
    .unwrap();
    let blocked_sender = sender;
    let blocked_metrics = Arc::clone(&metrics);
    let blocked_terminal = terminal.clone();
    let producer = std::thread::spawn(move || {
        send_pty_observation(
            &blocked_sender,
            PtyObservation::Output(blocked_terminal.clone(), vec![2; 7]),
            7,
            &blocked_metrics,
        )
        .unwrap();
        blocked_sender
            .send(PtyObservation::Exited(blocked_terminal, 0, None))
            .unwrap();
        blocked_sender
    });

    let deadline = Instant::now() + Duration::from_secs(1);
    while metrics.backpressured_bytes.load(Ordering::Relaxed) == 0 && Instant::now() < deadline {
        std::thread::yield_now();
    }
    assert_eq!(metrics.backpressured_bytes.load(Ordering::Relaxed), 7);
    assert!(matches!(
        receiver.recv().unwrap(),
        PtyObservation::Output(_, bytes) if bytes == [1]
    ));
    assert!(matches!(
        receiver.recv().unwrap(),
        PtyObservation::Output(_, bytes) if bytes == [2; 7]
    ));
    assert!(matches!(
        receiver.recv().unwrap(),
        PtyObservation::Exited(actual, 0, None) if actual == terminal
    ));
    let sender = producer.join().unwrap();
    drop(receiver);
    assert!(send_pty_observation(&sender, PtyObservation::Shutdown, 0, &metrics).is_err());
    assert_eq!(metrics.backpressured_bytes.load(Ordering::Relaxed), 7);
}

/// A [`ChildProcessProbe`] the test writes the OS's answers into.
///
/// Pid reuse is the case this fix turns on, and it cannot be raced for
/// against a real kernel: here the test simply says that the same number now
/// answers as a different process. A pid with no answer is a process the
/// platform cannot see.
#[derive(Default)]
struct ScriptedProbe(Mutex<BTreeMap<u32, (String, u32)>>);

impl ScriptedProbe {
    fn answers(&self, pid: u32, start_identity: &str, process_group: u32) {
        self.0
            .lock()
            .unwrap()
            .insert(pid, (start_identity.to_owned(), process_group));
    }

    /// One lookup behind both reads, so a pid is either a whole process or
    /// no process at all — the platform never half-answers here.
    fn answer(&self, pid: u32) -> std::io::Result<(String, u32)> {
        self.0
            .lock()
            .unwrap()
            .get(&pid)
            .cloned()
            .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::NotFound))
    }
}

impl ChildProcessProbe for ScriptedProbe {
    fn start_identity(&self, pid: u32) -> std::io::Result<String> {
        self.answer(pid).map(|(start_identity, _)| start_identity)
    }

    fn process_group(&self, pid: u32) -> std::io::Result<u32> {
        self.answer(pid).map(|(_, process_group)| process_group)
    }
}

#[test]
fn an_observed_child_stays_provable_until_its_release_is_dropped() {
    let children = Arc::new(SpawnedChildren::default());
    let probe = ScriptedProbe::default();
    probe.answers(4242, "start-a", 4242);

    let (identity, release) = children.observe(&probe, 4242, "daemon-owned-pty");
    assert_eq!(identity.start_identity, "start-a");
    let authority = ObservedChildren(Arc::clone(&children));
    // The durable store may only call a record `Running` while the child is
    // provable, so the proof has to outlive everything up to the exit commit.
    assert!(authority.verified(&identity).is_some());
    assert_eq!(children.0.lock().unwrap().len(), 1);

    drop(release);
    assert!(authority.verified(&identity).is_none());
    assert!(children.0.lock().unwrap().is_empty());
}

#[test]
fn releasing_an_exited_child_leaves_the_pid_its_successor_took() {
    const REUSED: u32 = 4243;
    let children = Arc::new(SpawnedChildren::default());
    let probe = ScriptedProbe::default();
    probe.answers(REUSED, "first-start", REUSED);
    let (first, first_release) = children.observe(&probe, REUSED, "daemon-owned-pty");

    // The kernel reaped the first child and handed the number to the next one.
    probe.answers(REUSED, "second-start", REUSED);
    let (second, second_release) = children.observe(&probe, REUSED, "daemon-owned-pty");

    let authority = ObservedChildren(Arc::clone(&children));
    drop(first_release);
    assert!(authority.verified(&first).is_none());
    assert!(
        authority.verified(&second).is_some(),
        "the live child lost the proof its namesake released"
    );
    assert_eq!(children.0.lock().unwrap().len(), 1);

    drop(second_release);
    assert!(authority.verified(&second).is_none());
    assert!(children.0.lock().unwrap().is_empty());
}

#[test]
fn a_long_run_of_short_lived_children_returns_the_registry_to_its_baseline() {
    const CHILDREN: u32 = 1024;
    let children = Arc::new(SpawnedChildren::default());
    let probe = ScriptedProbe::default();

    for pid in 1..=CHILDREN {
        probe.answers(pid, &format!("start-{pid}"), pid);
        let (_, release) = children.observe(&probe, pid, "daemon-owned-pty");
        assert!(release.is_some());
        drop(release);
        let observed = children.0.lock().unwrap().len();
        assert_eq!(observed, 0, "child {pid} left {observed} proof(s) behind");
    }
}

#[test]
fn a_child_the_platform_cannot_read_records_no_proof_and_needs_no_release() {
    let children = Arc::new(SpawnedChildren::default());

    let (identity, release) = children.observe(&ScriptedProbe::default(), 7, "daemon-owned-pty");

    // The unverifiable token stays visible so the record fails closed, but
    // nothing was recorded, so there is nothing to release either.
    assert_eq!(identity.start_identity, "daemon-owned-pty");
    assert_eq!(identity.process_group, 7);
    assert!(release.is_none());
    assert!(children.0.lock().unwrap().is_empty());
}

#[test]
#[allow(clippy::too_many_lines)] // One isolated process covers both real PTY transport owners.
fn exited_generic_and_agent_pty_transports_return_to_the_fd_baseline() {
    const TERMINALS_PER_OWNER: usize = 24;
    const FD_TOLERANCE: usize = 4;

    if std::env::var_os("USAGI_PTY_RECLAIM_TEST_HELPER").is_none() {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "runtime::daemon::tests::exited_generic_and_agent_pty_transports_return_to_the_fd_baseline",
                "--nocapture",
            ])
            .env("USAGI_PTY_RECLAIM_TEST_HELPER", "1")
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }

    let baseline = std::fs::read_dir("/dev/fd").unwrap().count();
    let metrics = Arc::new(TerminalPipelineMetrics::default());
    let children = Arc::new(SpawnedChildren::default());
    let shutdown = Arc::new(ShutdownRequest::new());
    let (mut generic, generic_observations) = DaemonPty::new(
        Arc::clone(&metrics),
        Arc::clone(&children),
        Arc::clone(&shutdown),
    );
    let (mut agent, agent_observations) =
        AgentPty::new(BTreeMap::new(), metrics, Arc::clone(&children), shutdown);
    let generation = DaemonGeneration::new();

    let generic_scope = TerminalLaunchScope {
        workspace_id: WorkspaceId::new(),
        session_id: Some(SessionId::new()),
        worktree_id: WorktreeId::new(),
    };
    let generic_request = TerminalLaunchRequest {
        profile_id: TerminalProfileId::new("login-shell").unwrap(),
        scope: generic_scope.clone(),
    };
    let generic_launch = usagi_core::domain::terminal_launch::ResolvedTerminalLaunch::new(
        usagi_core::domain::terminal_launch::DurableTerminalLaunchSnapshot::new(
            generic_request,
            1,
            "/bin/sh",
            vec![
                "-c".to_owned(),
                "printf generic-final; sleep 0.01".to_owned(),
            ],
            PathBuf::from("/"),
            [],
        )
        .unwrap(),
        BTreeMap::new(),
    )
    .unwrap();
    let generic_terminals = (0..TERMINALS_PER_OWNER)
        .map(|_| TerminalRef {
            daemon_generation: generation,
            terminal_id: TerminalId::new(),
            workspace_id: generic_scope.workspace_id,
            session_id: generic_scope.session_id,
            worktree_id: generic_scope.worktree_id,
        })
        .collect::<Vec<_>>();
    for terminal in &generic_terminals {
        generic
            .spawn(&generic_launch, terminal, Geometry { cols: 80, rows: 24 })
            .unwrap();
    }
    reclaim_generic_observations(&mut generic, &generic_observations, TERMINALS_PER_OWNER);
    assert!(generic.terminals.is_empty());

    let profile = AgentProfileId::new("codex").unwrap();
    let agent_scope = usagi_core::domain::agent::LaunchScope {
        workspace_id: WorkspaceId::new(),
        session_id: Some(SessionId::new()),
        worktree_id: WorktreeId::new(),
    };
    let agent_request = usagi_core::domain::agent::LaunchRequest {
        profile_id: profile.clone(),
        mode: usagi_core::domain::agent::LaunchMode::Interactive,
        model: None,
        resume: false,
        provider_resume: None,
        initial_prompt: None,
        scope: agent_scope.clone(),
        required_capabilities: BTreeSet::new(),
    };
    let plan = usagi_core::domain::agent::LaunchPlan::new(
        profile,
        1,
        "/bin/sh",
        vec!["-c".to_owned(), "printf agent-final; sleep 0.01".to_owned()],
        [],
        PathBuf::from("/"),
    )
    .unwrap();
    let agent_launch = DurableLaunchSnapshot::new(agent_request, plan);
    let agent_terminals = (0..TERMINALS_PER_OWNER)
        .map(|_| TerminalRef {
            daemon_generation: generation,
            terminal_id: TerminalId::new(),
            workspace_id: agent_scope.workspace_id,
            session_id: agent_scope.session_id,
            worktree_id: agent_scope.worktree_id,
        })
        .collect::<Vec<_>>();
    for terminal in &agent_terminals {
        agent
            .spawn(
                &agent_launch,
                &SpawnProvision::new([], Vec::new()),
                terminal,
            )
            .unwrap();
    }
    reclaim_agent_observations(&mut agent, &agent_observations, TERMINALS_PER_OWNER);
    assert!(agent.terminals.is_empty());
    // Both owners spawned real children through the real probe, so the
    // identity registry proves the leak is closed end to end and not only in
    // the unit tests' fake: every observation released exactly its own entry.
    assert!(children.0.lock().unwrap().is_empty());

    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let current = std::fs::read_dir("/dev/fd").unwrap().count();
        if current <= baseline + FD_TOLERANCE {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "PTY FDs did not return near baseline"
        );
        std::thread::yield_now();
    }
}

fn reclaim_generic_observations(
    pty: &mut DaemonPty,
    observations: &Receiver<PtyObservation>,
    expected_exits: usize,
) {
    let mut output = BTreeSet::new();
    let mut exits = 0;
    while exits != expected_exits {
        match observations.recv_timeout(Duration::from_secs(5)).unwrap() {
            PtyObservation::Output(terminal, bytes) => {
                assert_ne!(bytes, [] as [u8; 0]);
                output.insert(terminal.terminal_id.as_str().clone());
            }
            PtyObservation::Exited(terminal, 0, release) => {
                assert!(output.contains(&terminal.terminal_id.as_str()));
                assert!(pty.release(&terminal));
                assert!(!pty.release(&terminal));
                // The observer's contract: the identity proof dies with the
                // observation that reported the exit.
                drop(release);
                exits += 1;
            }
            PtyObservation::Exited(_, status, _) => {
                panic!("unexpected exit status {status}")
            }
            PtyObservation::Shutdown => panic!("unexpected observer shutdown"),
        }
    }
}

fn reclaim_agent_observations(
    pty: &mut AgentPty,
    observations: &Receiver<AgentPtyObservation>,
    expected_exits: usize,
) {
    let mut output = BTreeSet::new();
    let mut exits = 0;
    while exits != expected_exits {
        match observations.recv_timeout(Duration::from_secs(5)).unwrap() {
            AgentPtyObservation::Output(terminal, bytes) => {
                assert_ne!(bytes, [] as [u8; 0]);
                output.insert(terminal.terminal_id.as_str().clone());
            }
            AgentPtyObservation::Exited(terminal, 0, release) => {
                assert!(output.contains(&terminal.terminal_id.as_str()));
                assert!(pty.release(&terminal));
                assert!(!pty.release(&terminal));
                drop(release);
                exits += 1;
            }
            AgentPtyObservation::Exited(_, status, _) => {
                panic!("unexpected exit status {status}");
            }
            AgentPtyObservation::Shutdown => panic!("unexpected observer shutdown"),
        }
    }
}

/// Waits for `condition`, failing the test rather than hanging if the
/// projection worker never applies the queued work.
fn await_projection(condition: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !condition() {
        assert!(
            Instant::now() < deadline,
            "the projection worker did not apply queued work"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn projection_worker_resets_partial_urls_after_metadata_overflow() {
    let directory = tempfile::tempdir().unwrap();
    let mut projector = OutputPrProjector::new(FencedPrInventory::new(
        PrInventoryStore::new(directory.path()),
        GenerationRole::Active,
    ));
    let session = SessionId::new();
    let terminal = TerminalId::new();
    projector
        .observe_committed(
            terminal,
            Some(session),
            b" https://github.com/o/r/pull/11\n https://github.com/o/r/pu",
        )
        .unwrap();
    let projector = Arc::new(Mutex::new(projector));
    let projection = Arc::new(PrProjectionQueue::new());
    let shutdown = Arc::new(ShutdownRequest::new());
    // Fill before starting the consumer, so the item-bound reset is deterministic.
    for _ in 0..=usagi_daemon::usecase::pr_projection::QUEUE_ITEMS_MAX {
        projection.submit_closed(TerminalId::new(), None);
    }
    projection.submit_output(terminal, Some(session), b"ll/12\n".to_vec());
    projection.submit_closed(terminal, Some(session));
    projection.close();
    shutdown.request();
    let worker =
        start_pr_projection_worker(Arc::clone(&projector), Arc::clone(&projection), shutdown)
            .unwrap();
    worker.join().unwrap();
    let mut projector = projector.lock().unwrap();
    assert_eq!(projector.carried_terminals(), 0);
    let inventory = projector.snapshot(session).unwrap();
    assert_eq!(inventory.entries.len(), 1);
    assert_eq!(
        inventory.entries[0].identity.as_url(),
        "https://github.com/o/r/pull/11",
        "reset preserves discoveries without joining a pre-overflow partial URL"
    );
}

#[test]
fn the_projection_worker_owns_every_scan_and_durable_write() {
    let directory = tempfile::tempdir().unwrap();
    let projector = Arc::new(Mutex::new(OutputPrProjector::new(FencedPrInventory::new(
        PrInventoryStore::new(directory.path()),
        GenerationRole::Active,
    ))));
    let projection = Arc::new(PrProjectionQueue::new());
    let shutdown = Arc::new(ShutdownRequest::new());
    let worker = start_pr_projection_worker(
        Arc::clone(&projector),
        Arc::clone(&projection),
        Arc::clone(&shutdown),
    )
    .unwrap();
    let session = SessionId::new();
    let terminal = TerminalId::new();

    // A terminated candidate is credited by the worker, not by the submitter.
    projection.submit_output(
        terminal,
        Some(session),
        b"opened https://github.com/o/r/pull/11\n".to_vec(),
    );
    await_projection(|| {
        projector
            .lock()
            .is_ok_and(|mut projector| !projector.snapshot(session).unwrap().entries.is_empty())
    });

    // A gap must discard the carry instead of joining across dropped bytes.
    projection.submit_output(
        terminal,
        Some(session),
        b" https://github.com/o/r/pu".to_vec(),
    );
    projection.submit_gap(terminal);
    projection.submit_output(terminal, Some(session), b"ll/12\n".to_vec());
    // A candidate the output never terminated is credited when the terminal
    // closes, and not before.
    projection.submit_output(
        terminal,
        Some(session),
        b" https://github.com/o/r/pull/13".to_vec(),
    );
    projection.submit_closed(terminal, Some(session));
    await_projection(|| {
        projector
            .lock()
            .is_ok_and(|mut projector| projector.snapshot(session).unwrap().entries.len() == 2)
    });
    let urls: Vec<String> = projector
        .lock()
        .unwrap()
        .snapshot(session)
        .unwrap()
        .entries
        .iter()
        .map(|entry| entry.identity.as_url().to_owned())
        .collect();
    assert_eq!(
        urls,
        [
            "https://github.com/o/r/pull/11",
            "https://github.com/o/r/pull/13"
        ],
        "pull/12 was split across a gap and must not be synthesized"
    );

    // Closing retires the worker: `recv` returns `None` once drained. The
    // accept worker's guard is what closes it in production, including on an
    // unwind, so the guard's drop is the path under test.
    shutdown.request();
    drop(ClosePrProjectionOnExit {
        projection: Arc::clone(&projection),
    });
    worker.join().unwrap();
    assert_eq!(projection.recv(), None);
}

#[test]
#[allow(clippy::too_many_lines)] // PTY-to-IPC exit observation is one integration scenario.
fn generic_terminal_exit_reaches_its_resume_response() {
    let directory = tempfile::tempdir().unwrap();
    let workspace = WorkspaceId::new();
    let session = SessionId::new();
    let worktree = WorktreeId::new();
    let scope = TerminalLaunchScope {
        workspace_id: workspace,
        session_id: Some(session),
        worktree_id: worktree,
    };
    let metrics = Arc::new(TerminalPipelineMetrics::default());
    let (pty, observations) = DaemonPty::new(
        metrics,
        Arc::new(SpawnedChildren::default()),
        Arc::new(ShutdownRequest::new()),
    );
    let observer_stop = pty.observations.clone();
    let runtime = Arc::new(Mutex::new(GenericTerminalRuntime::new(
        DaemonGeneration::new(),
        TrustedLoginShell {
            workspaces: None,
            profile: LoginShellProfile::new(BTreeMap::new(), directory.path().to_path_buf()),
            environment: None,
            workspace_root: PathBuf::new(),
        },
        TestTerminalStore,
        pty,
        TestTerminalScope {
            scope: scope.clone(),
            working_directory: directory.path().to_path_buf(),
        },
    )));
    let projection = Arc::new(PrProjectionQueue::new());
    let shutdown = Arc::new(ShutdownRequest::new());
    let observer = start_terminal_observer(
        Arc::downgrade(&runtime),
        observations,
        Arc::clone(&projection),
        Arc::clone(&shutdown),
    )
    .unwrap();
    let projector = start_pr_projection_worker(
        Arc::new(Mutex::new(OutputPrProjector::new(FencedPrInventory::new(
            PrInventoryStore::new(directory.path()),
            GenerationRole::Active,
        )))),
        Arc::clone(&projection),
        Arc::clone(&shutdown),
    )
    .unwrap();
    let connection = ConnectionId::new();
    let client = ClientId::new();
    let launch = TerminalLaunchIntent {
        request: TerminalLaunchRequest {
            profile_id: TerminalProfileId::new("login-shell").unwrap(),
            scope,
        },
        geometry: TerminalGeometry { cols: 80, rows: 24 },
        launch_operation: None,
    };
    let terminal: TerminalRef = serde_json::from_value(
        request_terminal_json(
            &mut *runtime.lock().unwrap(),
            connection,
            client,
            RequestId::new(),
            TerminalAction::Launch,
            serde_json::to_value(TerminalRequest::Launch { intent: launch }).unwrap(),
            SnapshotWire::RawTail,
        )
        .unwrap()["terminal"]
            .clone(),
    )
    .unwrap();
    let subscription = request_terminal_json(
        &mut *runtime.lock().unwrap(),
        connection,
        client,
        RequestId::new(),
        TerminalAction::Attach,
        serde_json::to_value(TerminalRequest::Attach {
            terminal: terminal.clone(),
            geometry: None,
        })
        .unwrap(),
        SnapshotWire::RawTail,
    )
    .unwrap()["subscription"]
        .as_u64()
        .unwrap();
    let barrier = Arc::new(std::sync::Barrier::new(3));
    let racers = [
        (
            TerminalAction::Detach,
            TerminalRequest::Detach {
                terminal: terminal.clone(),
                subscription,
            },
        ),
        (
            TerminalAction::Resize,
            TerminalRequest::Resize {
                terminal: terminal.clone(),
                geometry: TerminalGeometry { cols: 81, rows: 25 },
            },
        ),
        (
            TerminalAction::Input,
            TerminalRequest::Input {
                terminal: terminal.clone(),
                subscription,
                input_seq: 0,
                input_operation: None,
                bytes: b"printf race\n".to_vec(),
            },
        ),
    ]
    .into_iter()
    .map(|(action, request)| {
        let runtime = Arc::clone(&runtime);
        let barrier = Arc::clone(&barrier);
        std::thread::spawn(move || {
            barrier.wait();
            request_terminal_json(
                &mut *runtime.lock().unwrap(),
                connection,
                client,
                RequestId::new(),
                action,
                serde_json::to_value(request).unwrap(),
                SnapshotWire::RawTail,
            )
        })
    })
    .collect::<Vec<_>>();
    for racer in racers {
        if let Err(error) = racer.join().unwrap() {
            assert_eq!(
                error.code,
                usagi_core::infrastructure::ipc::ErrorCode::StaleTarget
            );
        }
    }

    let exit_connection = ConnectionId::new();
    let exit_client = ClientId::new();
    let exit_subscription = request_terminal_json(
        &mut *runtime.lock().unwrap(),
        exit_connection,
        exit_client,
        RequestId::new(),
        TerminalAction::Attach,
        serde_json::to_value(TerminalRequest::Attach {
            terminal: terminal.clone(),
            geometry: None,
        })
        .unwrap(),
        SnapshotWire::RawTail,
    )
    .unwrap()["subscription"]
        .as_u64()
        .unwrap();
    request_terminal_json(
        &mut *runtime.lock().unwrap(),
        exit_connection,
        exit_client,
        RequestId::new(),
        TerminalAction::Input,
        serde_json::to_value(TerminalRequest::Input {
            terminal: terminal.clone(),
            subscription: exit_subscription,
            input_seq: 0,
            input_operation: None,
            bytes: b"exit\n".to_vec(),
        })
        .unwrap(),
        SnapshotWire::RawTail,
    )
    .unwrap();

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let response = request_terminal_json(
            &mut *runtime.lock().unwrap(),
            connection,
            client,
            RequestId::new(),
            TerminalAction::Resume,
            serde_json::to_value(TerminalRequest::Resume {
                terminal: terminal.clone(),
                after_offset: 0,
            })
            .unwrap(),
            SnapshotWire::RawTail,
        )
        .unwrap();
        if response["exited"] == true {
            break;
        }
        assert!(Instant::now() < deadline, "terminal exit was not observed");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(runtime.lock().unwrap().exit(&terminal, 0).is_err());
    shutdown.request();
    observer_stop.send(PtyObservation::Shutdown).unwrap();
    projection.close();
    observer.join().unwrap();
    projector.join().unwrap();
}

#[test]
fn restart_from_another_directory_launches_terminals_at_the_restored_root() {
    let temporary = tempfile::tempdir().unwrap();
    let original_root = temporary.path().join("original-root");
    let restart_directory = temporary.path().join("restart-directory");
    let daemon_state = temporary.path().join("shared-daemon");
    std::fs::create_dir_all(&original_root).unwrap();
    std::fs::create_dir_all(&restart_directory).unwrap();

    let first = open_session_runtime(
        original_root.clone(),
        &daemon_state,
        temporary.path(),
        usagi_core::domain::id::DaemonGeneration::new(),
    )
    .unwrap();
    drop(first);
    let restored = open_session_runtime(
        restart_directory,
        &daemon_state,
        temporary.path(),
        usagi_core::domain::id::DaemonGeneration::new(),
    )
    .unwrap();

    let profile =
        LoginShellProfile::new(BTreeMap::new(), trusted_repository_root(&restored).unwrap());
    let launch = profile
        .resolve(&TerminalLaunchRequest {
            profile_id: TerminalProfileId::new("login-shell").unwrap(),
            scope: TerminalLaunchScope {
                workspace_id: WorkspaceId::new(),
                session_id: Some(SessionId::new()),
                worktree_id: WorktreeId::new(),
            },
        })
        .unwrap();

    assert_eq!(launch.snapshot.working_directory, original_root);
}

#[test]
fn root_composition_resolves_an_available_session_by_stable_id() {
    struct SuccessfulGit;
    impl usagi_core::infrastructure::git::GitRunner for SuccessfulGit {
        fn run(
            &self,
            _: &Path,
            _: &[&str],
        ) -> anyhow::Result<usagi_core::infrastructure::git::GitOutput> {
            Ok(usagi_core::infrastructure::git::GitOutput {
                success: true,
                stdout: String::new(),
                stderr: String::new(),
            })
        }
    }

    struct NoopSessionWorktreeIo;
    impl usagi_daemon::usecase::session_runtime::SessionWorktreeIo for NoopSessionWorktreeIo {
        fn path_occupied(&self, _: &Path) -> bool {
            false
        }
        fn canonical_path(&self, path: &Path) -> Option<PathBuf> {
            Some(path.to_path_buf())
        }
        fn is_repo_root(&self, _: &Path) -> bool {
            false
        }
        fn is_linked_worktree(&self, _: &Path) -> bool {
            true
        }
        fn build_session_tree(
            &self,
            _: &dyn usagi_core::infrastructure::git::GitRunner,
            _: &Path,
            _: &Path,
            _: &str,
            _: Option<&str>,
        ) -> anyhow::Result<()> {
            Ok(())
        }
        fn run_setup_command(&self, _: &Path, _: &str) -> anyhow::Result<()> {
            Ok(())
        }
        fn remove_session_tree(
            &self,
            _: &dyn usagi_core::infrastructure::git::GitRunner,
            _: &Path,
            _: bool,
        ) -> anyhow::Result<()> {
            Ok(())
        }
    }

    let temporary = tempfile::tempdir().unwrap();
    let runtime = Arc::new(Mutex::new(
        SessionRuntime::open_at(
            temporary.path().join("repository"),
            FileSessionLifecycle::new(&temporary.path().join("daemon")),
            temporary.path(),
            DaemonGeneration::new(),
            SuccessfulGit,
            NoopSessionWorktreeIo,
        )
        .unwrap(),
    ));
    perform_create(
        &runtime,
        &SuccessfulGit,
        &usagi_core::domain::id::OperationId::new().to_string(),
        &serde_json::json!({"name": "one"}),
    )
    .unwrap();

    let runtime = runtime.lock().unwrap();
    let session_id = runtime.session_id("one").unwrap();
    assert!(runtime.session_scope_by_id(session_id).is_ok());
}

#[test]
fn root_dispatch_admission_does_not_reparent_existing_session() {
    use usagi_core::domain::agent::{
        AgentStatus, CallerRef, DispatchBinding, DispatchRun, ModelSelector, RunStatus, WorkerRef,
    };
    use usagi_core::domain::id::{AgentId, OperationId as DispatchOperationId};
    use usagi_core::infrastructure::store::dispatch::{
        AgentAdmissionReservation, CredentialProvenance,
    };

    let temporary = tempfile::tempdir().unwrap();
    let dispatch = DispatchStore::new(temporary.path());
    let workspace = WorkspaceId::new();
    let session = SessionId::new();
    let mut worker = dispatch
        .upsert_agent_by_runtime_model(
            workspace,
            Some(session),
            AgentProfileId::new("claude").unwrap(),
            ModelSelector::new("test").unwrap(),
        )
        .unwrap();
    let agent_id = worker.agent_id;
    worker.status = AgentStatus::Starting;
    let initial_parent = SessionId::new();
    dispatch
        .record_session_parent(workspace, session, Some(initial_parent))
        .unwrap();
    dispatch
        .upsert_binding(DispatchBinding {
            run_id: DispatchOperationId::new(),
            caller: CallerRef {
                session_id: Some(SessionId::new()),
                agent_id: AgentId::new(),
            },
            worker: WorkerRef {
                session_id: Some(session),
                agent_id,
            },
        })
        .unwrap();

    let conflicting = DispatchOperationId::new();
    dispatch
        .reserve_admission(
            worker,
            DispatchRun {
                run_id: conflicting,
                agent_id,
                prompt: "dispatch without reparenting".into(),
                started_at: chrono::Utc::now(),
                ended_at: None,
                status: RunStatus::Preparing,
            },
            DispatchBinding {
                run_id: conflicting,
                caller: CallerRef {
                    session_id: Some(SessionId::new()),
                    agent_id: AgentId::new(),
                },
                worker: WorkerRef {
                    session_id: Some(session),
                    agent_id,
                },
            },
            AgentAdmissionReservation {
                operation_id: conflicting,
                semantic_key: "dispatch-existing".into(),
                credential_provenance: CredentialProvenance::DaemonMintedEphemeral,
            },
        )
        .unwrap();
    assert!(dispatch.run(conflicting).unwrap().is_some());
    assert!(dispatch.admission(conflicting).unwrap().is_some());
    assert_eq!(
        dispatch.session_parent(workspace, session).unwrap(),
        Some(initial_parent)
    );
}

/// A delegation builds its worktree before it can dispatch into it, so a
/// daemon that died in that window left a session no caller owns. The next
/// start rolls exactly those back — and leaves the ones whose dispatch did
/// reach the store, because that operation's outcome is the dispatch side's
/// to decide (#611).
#[test]
fn startup_compensates_only_delegated_creates_with_nothing_dispatched() {
    let temporary = tempfile::tempdir().unwrap();
    let sessions = Arc::new(Mutex::new(
        SessionRuntime::open_at(
            temporary.path().join("repository"),
            FileSessionLifecycle::new(&temporary.path().join("daemon")),
            temporary.path(),
            DaemonGeneration::new(),
            AlwaysSuccessfulGit,
            PermissiveSessionWorktreeIo,
        )
        .unwrap(),
    ));
    let dispatch = DispatchStore::new(temporary.path().join("dispatch"));
    let teardown = TeardownSignal::new();
    let delegate = |name: &str| {
        let operation = usagi_core::domain::id::OperationId::new();
        perform_delegated_create(
            &sessions,
            &AlwaysSuccessfulGit,
            &operation.to_string(),
            &serde_json::json!({"name": name}),
        )
        .unwrap();
        operation
    };

    let orphan = delegate("orphan");
    let dispatched = delegate("dispatched");
    // A plain `session_create` is complete on its own and is never a
    // compensation candidate.
    perform_create(
        &sessions,
        &AlwaysSuccessfulGit,
        &usagi_core::domain::id::OperationId::new().to_string(),
        &serde_json::json!({"name": "plain"}),
    )
    .unwrap();
    // The dispatched delegation reached the dispatch store, which now owns
    // that operation's outcome.
    let agent = usagi_core::domain::agent::Agent {
        agent_id: usagi_core::domain::id::AgentId::new(),
        session_id: None,
        runtime: usagi_core::domain::agent::AgentProfileId::new("claude").unwrap(),
        model: usagi_core::domain::agent::ModelSelector::new("test").unwrap(),
        status: usagi_core::domain::agent::AgentStatus::Idle,
        current_run: None,
    };
    dispatch
        .upsert_run(usagi_core::domain::agent::DispatchRun {
            run_id: dispatched,
            agent_id: agent.agent_id,
            prompt: "finish".into(),
            started_at: chrono::Utc::now(),
            ended_at: None,
            status: usagi_core::domain::agent::RunStatus::Running,
        })
        .unwrap();

    let bound = bound_to(
        &temporary.path().join("tenants"),
        &temporary.path().join("repository"),
        Arc::clone(&sessions),
        WorkspaceId::new(),
    );
    assert_eq!(
        reconcile_orphan_delegations(&bound, &dispatch, &teardown),
        1
    );

    let names = |lifecycle: &str| {
        sessions.lock().unwrap().snapshot().unwrap()["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|session| session["lifecycle"] == lifecycle)
            .map(|session| session["name"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    assert_eq!(names("deleting"), ["orphan"]);
    assert_eq!(names("available"), ["dispatched", "plain"]);
    // The teardown worker was woken for the admitted compensation, and the
    // durable plan takes the branch with the worktree.
    assert!(teardown.wait(std::time::Duration::from_millis(1)));
    let pending = sessions.lock().unwrap().pending_teardowns().unwrap();
    assert_eq!(pending.len(), 1);
    assert!(pending[0].force && pending[0].delete_branch);

    // A second start finds nothing new: the orphan is already `Deleting`, so
    // it is the teardown worker's, not another compensation's.
    assert_eq!(
        reconcile_orphan_delegations(&bound, &dispatch, &teardown),
        0
    );
    assert_ne!(orphan, dispatched);
}

#[test]
fn a_failed_delegated_setup_is_compensated_before_dispatch() {
    use usagi_core::domain::agent::CallerRef;
    use usagi_daemon::usecase::session_runtime::{DelegationReconcile, SessionRuntimeError};

    let temporary = tempfile::tempdir().unwrap();
    let repository = temporary.path().join("repository");
    std::fs::create_dir_all(repository.join(".usagi")).unwrap();
    std::fs::write(
        repository.join(".usagi/config.toml"),
        "[session]\nsetup_commands = [\"fail\"]\n",
    )
    .unwrap();
    let sessions = Arc::new(Mutex::new(
        SessionRuntime::open_at(
            repository,
            FileSessionLifecycle::new(&temporary.path().join("daemon")),
            temporary.path(),
            DaemonGeneration::new(),
            AlwaysSuccessfulGit,
            FailingSetupSessionWorktreeIo,
        )
        .unwrap(),
    ));
    let caller = CallerRef {
        session_id: Some(SessionId::new()),
        agent_id: usagi_core::domain::id::AgentId::new(),
    };
    let operation_id = usagi_core::domain::id::OperationId::new().to_string();
    let create_error = perform_delegated_create(
        &sessions,
        &AlwaysSuccessfulGit,
        &operation_id,
        &serde_json::json!({
            "name": "setup-failed",
            "parent_session_id": caller.session_id,
            "creator_agent_id": caller.agent_id,
        }),
    )
    .unwrap_err();
    let teardown = TeardownSignal::new();

    let compensated = dispatch::session::compensate_failed_delegated_initialize(
        &sessions,
        &teardown,
        &caller,
        "setup-failed",
        &operation_id,
        create_error,
    );

    let SessionRuntimeError::Delegation(failure) = compensated else {
        panic!("the failed setup must report delegation reconciliation");
    };
    assert_eq!(failure.reconcile, DelegationReconcile::Compensated);
    assert_eq!(failure.run_operation_id, operation_id);
    let pending = sessions.lock().unwrap().pending_teardowns().unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].name, "setup-failed");
    assert!(teardown.wait(std::time::Duration::from_millis(1)));

    // A pre-effect error with another operation ID must not compensate an
    // already-existing session that happens to have the requested name.
    std::fs::remove_file(
        sessions
            .lock()
            .unwrap()
            .repository_root()
            .join(".usagi/config.toml"),
    )
    .unwrap();
    perform_create(
        &sessions,
        &AlwaysSuccessfulGit,
        &usagi_core::domain::id::OperationId::new().to_string(),
        &serde_json::json!({
            "name": "existing",
            "parent_session_id": caller.session_id,
            "creator_agent_id": caller.agent_id,
        }),
    )
    .unwrap();
    let pre_effect = SessionRuntimeError::InvalidRole("refused".into());
    assert_eq!(
        dispatch::session::compensate_failed_delegated_initialize(
            &sessions,
            &teardown,
            &caller,
            "existing",
            &usagi_core::domain::id::OperationId::new().to_string(),
            pre_effect.clone(),
        ),
        pre_effect
    );
    assert!(sessions.lock().unwrap().session_id("existing").is_ok());
}

/// Whether a failed dispatch rolls its session back is decided by the failure,
/// not by the caller: an unknown spawn outcome must keep the worktree, because
/// a worker may be running in it (#611).
#[test]
fn an_unknown_spawn_outcome_keeps_the_delegated_session_and_a_definite_one_rolls_it_back() {
    use usagi_core::infrastructure::ipc::{ErrorCode, ProtocolError};
    use usagi_daemon::usecase::session_runtime::DelegationReconcile;

    let temporary = tempfile::tempdir().unwrap();
    let sessions = Arc::new(Mutex::new(
        SessionRuntime::open_at(
            temporary.path().join("repository"),
            FileSessionLifecycle::new(&temporary.path().join("daemon")),
            temporary.path(),
            DaemonGeneration::new(),
            AlwaysSuccessfulGit,
            PermissiveSessionWorktreeIo,
        )
        .unwrap(),
    ));
    // Bound before the test poisons the runtime lock: the compensation path
    // under test is the one that meets an unreadable workspace, not a
    // fixture that cannot be built.
    let bound = bound_to(
        &temporary.path().join("tenants"),
        &temporary.path().join("repository"),
        Arc::clone(&sessions),
        WorkspaceId::new(),
    );
    let teardown = TeardownSignal::new();
    let run = usagi_core::domain::id::OperationId::new().to_string();
    let delegate = |name: &str| {
        perform_delegated_create(
            &sessions,
            &AlwaysSuccessfulGit,
            &usagi_core::domain::id::OperationId::new().to_string(),
            &serde_json::json!({"name": name}),
        )
        .unwrap();
        sessions.lock().unwrap().session_id(name).unwrap()
    };
    let compensate = |name: &str, id, code| {
        dispatch::session::compensate_delegation(
            &sessions,
            &teardown,
            id,
            name,
            &run,
            ProtocolError::new(code, "refused"),
        )
    };

    // Unknown: the session stays available and the caller is told to
    // reconcile it.
    let retained_id = delegate("retained");
    let retained = compensate("retained", retained_id, ErrorCode::OwnershipUnknown);
    let SessionRuntimeError::Delegation(retained) = retained else {
        panic!("a failed delegation reports a delegation failure");
    };
    assert_eq!(retained.reconcile, DelegationReconcile::Retained);
    assert_eq!(retained.session_id, retained_id);
    assert_eq!(retained.run_operation_id, run);
    assert!(sessions.lock().unwrap().session_id("retained").is_ok());

    // Definite: the session is rolled back by a durable teardown.
    let rolled_back_id = delegate("rolled-back");
    let compensated = compensate("rolled-back", rolled_back_id, ErrorCode::Unavailable);
    let SessionRuntimeError::Delegation(compensated) = compensated else {
        panic!("a failed delegation reports a delegation failure");
    };
    assert_eq!(compensated.reconcile, DelegationReconcile::Compensated);
    assert_eq!(
        sessions.lock().unwrap().pending_teardowns().unwrap()[0].name,
        "rolled-back"
    );
    // A session the compensation cannot find is also nothing left behind: an
    // earlier attempt's teardown already removed it.
    let already_gone = compensate("never-created", rolled_back_id, ErrorCode::Unavailable);
    let SessionRuntimeError::Delegation(already_gone) = already_gone else {
        panic!("a failed delegation reports a delegation failure");
    };
    assert_eq!(already_gone.reconcile, DelegationReconcile::Compensated);

    // A rollback that cannot be admitted at all leaves the session present,
    // and says so rather than claiming a clean rejection.
    let poisoned = Arc::clone(&sessions);
    let _ = std::thread::spawn(move || {
        let _guard = poisoned.lock().unwrap();
        panic!("poison the session lock");
    })
    .join();
    let failed = compensate("rolled-back", rolled_back_id, ErrorCode::Unavailable);
    let SessionRuntimeError::Delegation(failed) = failed else {
        panic!("a failed delegation reports a delegation failure");
    };
    assert_eq!(failed.reconcile, DelegationReconcile::CompensationFailed);
    // The same poisoned lock makes the startup reconcile report nothing
    // rather than guessing at an empty candidate set.
    assert_eq!(
        reconcile_orphan_delegations(
            &bound,
            &DispatchStore::new(temporary.path().join("dispatch")),
            &teardown
        ),
        0
    );
}

/// A delegation that fails answers with structured state, not a sentence: the
/// caller has to tell a clean rejection from a session that is still there
/// because its worker's fate is unknown (#611).
#[test]
fn a_failed_delegation_reports_its_reconcile_state_on_the_wire() {
    use usagi_core::infrastructure::ipc::{ErrorCode, SideEffect};
    use usagi_daemon::usecase::session_runtime::{DelegationFailure, DelegationReconcile};

    let session_id = SessionId::new();
    let run = usagi_core::domain::id::OperationId::new().to_string();
    let envelope_for = |reconcile: DelegationReconcile, code: ErrorCode| {
        session_response_envelope(
            usagi_core::infrastructure::ipc::SessionAction::DelegateBrief,
            Err(SessionRuntimeError::Delegation(DelegationFailure {
                code,
                message: "dispatch runtime executable is unavailable".into(),
                session_id,
                run_operation_id: run.clone(),
                reconcile,
            })),
            usagi_core::infrastructure::ipc::RequestId("delegate".into()),
            &session_test_hello(),
        )
    };

    let compensated = envelope_for(DelegationReconcile::Compensated, ErrorCode::InvalidArgument);
    let error = response_error(&compensated);
    assert_eq!(error.code, ErrorCode::InvalidArgument);
    // A rolled-back delegation left nothing behind.
    assert_eq!(error.side_effect, SideEffect::None);
    let details = error.details.unwrap();
    assert_eq!(details["reconcile"], "compensated");
    assert_eq!(details["run_operation_id"], run);
    assert_eq!(
        details["session_id"],
        serde_json::to_value(session_id).unwrap()
    );

    for (reconcile, token) in [
        (DelegationReconcile::Retained, "retained"),
        (
            DelegationReconcile::CompensationFailed,
            "compensation_failed",
        ),
    ] {
        let error = response_error(&envelope_for(reconcile, ErrorCode::OwnershipUnknown));
        assert_eq!(error.code, ErrorCode::OwnershipUnknown);
        // Something durable is still there, so the caller must reconcile it
        // rather than assume a clean rejection.
        assert_eq!(error.side_effect, SideEffect::PartialOrUnknown);
        assert_eq!(error.details.unwrap()["reconcile"], token);
    }
}

/// The protocol error one response envelope carries, or a failure naming what
/// it carried instead.
fn response_error(
    envelope: &usagi_core::infrastructure::ipc::Envelope,
) -> usagi_core::infrastructure::ipc::ProtocolError {
    match &envelope.kind {
        usagi_core::infrastructure::ipc::EnvelopeKind::Response {
            outcome: usagi_core::infrastructure::ipc::ResponseOutcome::Error(error),
            ..
        } => error.clone(),
        other => panic!("expected an error response, got {other:?}"),
    }
}

/// A Git runner that reports success for everything, for composition tests
/// whose subject is the durable lifecycle rather than Git.
struct AlwaysSuccessfulGit;
impl usagi_core::infrastructure::git::GitRunner for AlwaysSuccessfulGit {
    fn run(
        &self,
        _: &Path,
        _: &[&str],
    ) -> anyhow::Result<usagi_core::infrastructure::git::GitOutput> {
        Ok(usagi_core::infrastructure::git::GitOutput {
            success: true,
            stdout: String::new(),
            stderr: String::new(),
        })
    }
}

/// Worktree IO used to prove that a deterministic setup failure enters the
/// delegated-create compensation path before worker dispatch.
struct FailingSetupSessionWorktreeIo;
impl usagi_daemon::usecase::session_runtime::SessionWorktreeIo for FailingSetupSessionWorktreeIo {
    fn path_occupied(&self, _: &Path) -> bool {
        false
    }
    fn canonical_path(&self, path: &Path) -> Option<PathBuf> {
        Some(path.to_path_buf())
    }
    fn is_repo_root(&self, _: &Path) -> bool {
        false
    }
    fn is_linked_worktree(&self, _: &Path) -> bool {
        true
    }
    fn build_session_tree(
        &self,
        _: &dyn usagi_core::infrastructure::git::GitRunner,
        _: &Path,
        _: &Path,
        _: &str,
        _: Option<&str>,
    ) -> anyhow::Result<()> {
        Ok(())
    }
    fn run_setup_command(&self, _: &Path, _: &str) -> anyhow::Result<()> {
        Err(anyhow::anyhow!("injected setup failure"))
    }
    fn remove_session_tree(
        &self,
        _: &dyn usagi_core::infrastructure::git::GitRunner,
        _: &Path,
        _: bool,
    ) -> anyhow::Result<()> {
        Ok(())
    }
}

/// Worktree IO that accepts every managed path and performs no effect.
struct PermissiveSessionWorktreeIo;
impl usagi_daemon::usecase::session_runtime::SessionWorktreeIo for PermissiveSessionWorktreeIo {
    fn path_occupied(&self, _: &Path) -> bool {
        false
    }
    fn canonical_path(&self, path: &Path) -> Option<PathBuf> {
        Some(path.to_path_buf())
    }
    fn is_repo_root(&self, _: &Path) -> bool {
        false
    }
    fn is_linked_worktree(&self, _: &Path) -> bool {
        true
    }
    fn build_session_tree(
        &self,
        _: &dyn usagi_core::infrastructure::git::GitRunner,
        _: &Path,
        _: &Path,
        _: &str,
        _: Option<&str>,
    ) -> anyhow::Result<()> {
        Ok(())
    }
    fn run_setup_command(&self, _: &Path, _: &str) -> anyhow::Result<()> {
        Ok(())
    }
    fn remove_session_tree(
        &self,
        _: &dyn usagi_core::infrastructure::git::GitRunner,
        _: &Path,
        _: bool,
    ) -> anyhow::Result<()> {
        Ok(())
    }
}

/// One process's durable runtime state over a real data directory.
fn sharded_state(
    data_dir: &Path,
    generation: DaemonGeneration,
) -> usagi_daemon::usecase::resources::durable::ShardedRuntimeState {
    open_runtime_state(
        data_dir,
        generation,
        &Arc::new(SpawnedChildren::default()),
        GENERIC_TERMINAL_LIMIT,
    )
    .unwrap()
}

/// The shard document one generation wrote, as raw bytes.
fn shard_bytes(data_dir: &Path, generation: DaemonGeneration) -> Vec<u8> {
    std::fs::read(shard_path(data_dir, generation)).unwrap()
}

fn shard_path(data_dir: &Path, generation: DaemonGeneration) -> PathBuf {
    data_dir
        .join("daemon")
        .join("shards")
        .join(format!("{}.json", generation.as_str()))
}

/// One durable generic terminal record, reserved and owned by `generation`.
fn reserved_terminal_record(
    generation: DaemonGeneration,
) -> usagi_daemon::usecase::generic_terminal::DurableTerminalRecord {
    let workspace = WorkspaceId::new();
    let session = SessionId::new();
    let worktree = WorktreeId::new();
    let scope = TerminalLaunchScope {
        workspace_id: workspace,
        session_id: Some(session),
        worktree_id: worktree,
    };
    let terminal = TerminalRef {
        daemon_generation: generation,
        terminal_id: TerminalId::new(),
        workspace_id: workspace,
        session_id: Some(session),
        worktree_id: worktree,
    };
    usagi_daemon::usecase::generic_terminal::DurableTerminalRecord {
        terminal,
        operation: usagi_core::domain::id::CompletionFence {
            workspace_id: workspace,
            session_id: Some(session),
            operation_id: usagi_core::domain::id::OperationId::new(),
            owner_daemon_generation: generation,
            execution_attempt: 1,
            lifecycle_attempt: 1,
            expected_revision: 1,
        },
        launch: usagi_core::domain::terminal_launch::DurableTerminalLaunchSnapshot::new(
            TerminalLaunchRequest {
                profile_id: TerminalProfileId::new("login-shell").unwrap(),
                scope,
            },
            1,
            "sh",
            Vec::new(),
            PathBuf::from("/tmp"),
            [],
        )
        .unwrap(),
        state: usagi_daemon::usecase::terminal::TerminalRuntimeState::Reserved,
        process: None,
        launch_digest: Some("digest".to_owned()),
        continuation: None,
        resume_source: None,
        resumed_from: None,
        superseded_by: None,
        screen_checkpoint: None,
    }
}

fn terminal_truth(generation: DaemonGeneration) -> TerminalStoreSnapshot {
    TerminalStoreSnapshot {
        records: vec![reserved_terminal_record(generation)],
        ..TerminalStoreSnapshot::default()
    }
}

#[test]
fn the_terminal_store_writes_this_generations_own_shard() {
    let dir = tempfile::tempdir().unwrap();
    let generation = DaemonGeneration::new();
    let mut store = ShardedTerminalStore::new(sharded_state(dir.path(), generation));

    store.save(terminal_truth(generation)).unwrap();

    // The shard is named after its only writer and carries the record itself.
    let document: serde_json::Value =
        serde_json::from_slice(&shard_bytes(dir.path(), generation)).unwrap();
    assert_eq!(document["owner"], generation.as_str());
    assert_eq!(
        document["schema"],
        usagi_daemon::usecase::resources::shard::SHARD_SCHEMA
    );
    let resources = document["resources"].as_array().unwrap();
    assert_eq!(resources.len(), 1);
    assert_eq!(resources[0]["kind"], "terminal");
    assert_eq!(resources[0]["state"], "reserved");
    assert!(resources[0]["payload"].is_string());
    // The capacity claim is durable before the reservation the spawn follows.
    assert!(dir.path().join("daemon").join("allocations.json").exists());
}

#[test]
#[allow(clippy::too_many_lines)] // Two daemon instances and every fenced effect form one restart contract.
fn generic_terminal_restart_hydrates_inventory_and_preserves_records() {
    let dir = tempfile::tempdir().unwrap();
    let first_generation = DaemonGeneration::new();
    let second_generation = DaemonGeneration::new();
    let workspace = WorkspaceId::new();
    let session = SessionId::new();
    let worktree = WorktreeId::new();
    let scope = TerminalLaunchScope {
        workspace_id: workspace,
        session_id: Some(session),
        worktree_id: worktree,
    };
    let request = TerminalLaunchRequest {
        profile_id: TerminalProfileId::new("login-shell").unwrap(),
        scope: scope.clone(),
    };
    let first_effects = Arc::new(Mutex::new(RestartEffects::default()));
    let mut first = GenericTerminalRuntime::new(
        first_generation,
        TrustedLoginShell {
            workspaces: None,
            profile: LoginShellProfile::new(BTreeMap::new(), dir.path().to_path_buf()),
            environment: None,
            workspace_root: PathBuf::new(),
        },
        ShardedTerminalStore::new(sharded_state(dir.path(), first_generation)),
        RestartPty(Arc::clone(&first_effects)),
        TestTerminalScope {
            scope: scope.clone(),
            working_directory: dir.path().to_path_buf(),
        },
    );
    let old_terminal: TerminalRef = serde_json::from_value(
        request_terminal_json(
            &mut first,
            ConnectionId::new(),
            ClientId::new(),
            RequestId::new(),
            TerminalAction::Launch,
            serde_json::to_value(TerminalRequest::Launch {
                intent: TerminalLaunchIntent {
                    request: request.clone(),
                    geometry: TerminalGeometry { cols: 80, rows: 24 },
                    launch_operation: None,
                },
            })
            .unwrap(),
            SnapshotWire::RawTail,
        )
        .unwrap()["terminal"]
            .clone(),
    )
    .unwrap();
    assert_eq!(first_effects.lock().unwrap().spawns, 1);
    drop(first);

    // The restarted process owns a new generation, so the old record reaches it
    // through the retained shard its dead owner wrote, never by rewriting it.
    let before_restart = sharded_state(dir.path(), second_generation)
        .hydrate()
        .unwrap();
    assert_eq!(before_restart.interrupted, 1);
    let old_record = before_restart.terminals.records[0].clone();
    let reconciled = before_restart.terminals;
    let second_effects = Arc::new(Mutex::new(RestartEffects::default()));
    let second_store = ShardedTerminalStore::new(sharded_state(dir.path(), second_generation));
    let mut second = GenericTerminalRuntime::from_snapshot(
        second_generation,
        TrustedLoginShell {
            workspaces: None,
            profile: LoginShellProfile::new(BTreeMap::new(), dir.path().to_path_buf()),
            environment: None,
            workspace_root: PathBuf::new(),
        },
        second_store,
        RestartPty(Arc::clone(&second_effects)),
        TestTerminalScope {
            scope: scope.clone(),
            working_directory: dir.path().to_path_buf(),
        },
        reconciled,
    )
    .unwrap();

    let inventory = TerminalOwner::inventory(&second, &scope);
    assert_eq!(inventory.len(), 1);
    assert!(inventory[0].terminal.fences(&old_terminal));
    assert!(!inventory[0].live);
    for (action, request) in [
        (
            TerminalAction::Attach,
            TerminalRequest::Attach {
                terminal: old_terminal.clone(),
                geometry: None,
            },
        ),
        (
            TerminalAction::Resize,
            TerminalRequest::Resize {
                terminal: old_terminal.clone(),
                geometry: TerminalGeometry {
                    cols: 100,
                    rows: 40,
                },
            },
        ),
        (
            TerminalAction::Input,
            TerminalRequest::Input {
                terminal: old_terminal.clone(),
                subscription: 1,
                input_seq: 0,
                input_operation: None,
                bytes: b"must-not-run".to_vec(),
            },
        ),
    ] {
        let error = request_terminal_json(
            &mut second,
            ConnectionId::new(),
            ClientId::new(),
            RequestId::new(),
            action,
            serde_json::to_value(request).unwrap(),
            SnapshotWire::RawTail,
        )
        .unwrap_err();
        assert_eq!(
            error.code,
            usagi_core::infrastructure::ipc::ErrorCode::OwnershipUnknown
        );
    }
    assert_eq!(*second_effects.lock().unwrap(), RestartEffects::default());

    let new_terminal: TerminalRef = serde_json::from_value(
        request_terminal_json(
            &mut second,
            ConnectionId::new(),
            ClientId::new(),
            RequestId::new(),
            TerminalAction::Launch,
            serde_json::to_value(TerminalRequest::Launch {
                intent: TerminalLaunchIntent {
                    request,
                    geometry: TerminalGeometry { cols: 80, rows: 24 },
                    launch_operation: None,
                },
            })
            .unwrap(),
            SnapshotWire::RawTail,
        )
        .unwrap()["terminal"]
            .clone(),
    )
    .unwrap();
    assert!(!new_terminal.fences(&old_terminal));
    assert_eq!(second_effects.lock().unwrap().spawns, 1);

    let after_launch = sharded_state(dir.path(), second_generation)
        .hydrate()
        .unwrap()
        .terminals;
    assert_eq!(after_launch.records.len(), 2);
    // The old owner's shard still holds its record exactly as it left it.
    assert_ne!(shard_bytes(dir.path(), first_generation), [] as [u8; 0]);
    let retained = after_launch
        .records
        .iter()
        .find(|record| record.terminal.fences(&old_terminal))
        .unwrap();
    assert_eq!(retained.terminal, old_record.terminal);
    assert_eq!(retained.operation, old_record.operation);
    assert_eq!(retained.launch, old_record.launch);
    assert_eq!(
        retained.state,
        usagi_daemon::usecase::terminal::TerminalRuntimeState::ReconcileRequired(
            usagi_daemon::usecase::terminal::TerminalReconcileState::IdentityUnknown,
        )
    );
}

#[test]
fn a_corrupt_or_unknown_shard_fails_closed_without_effect_or_overwrite() {
    let dir = tempfile::tempdir().unwrap();
    let generation = DaemonGeneration::new();
    // Write the shard the way a first start would.
    ShardedTerminalStore::new(sharded_state(dir.path(), generation))
        .save(terminal_truth(generation))
        .unwrap();
    let path = shard_path(dir.path(), generation);
    for bytes in [
        b"{broken".as_slice(),
        br#"{"schema":"usagi-owner-shard-v999"}"#.as_slice(),
    ] {
        std::fs::write(&path, bytes).unwrap();
        let preserved = std::fs::read(&path).unwrap();
        assert!(sharded_state(dir.path(), generation).hydrate().is_err());
        // Startup fails closed and leaves the last bytes for inspection.
        assert_eq!(std::fs::read(&path).unwrap(), preserved);
    }
}

#[test]
fn both_stores_share_one_shard_without_clobbering_each_other() {
    let dir = tempfile::tempdir().unwrap();
    let generation = DaemonGeneration::new();
    let mut agents = ShardedAgentStore::new(sharded_state(dir.path(), generation));
    let mut terminals = ShardedTerminalStore::new(sharded_state(dir.path(), generation));

    // Two stores, one document, and every write a compare-and-swap: the Agent
    // save must not erase the terminal reservation or the other way round.
    terminals.save(terminal_truth(generation)).unwrap();
    agents.save(RuntimeStoreSnapshot::default()).unwrap();

    let document: serde_json::Value =
        serde_json::from_slice(&shard_bytes(dir.path(), generation)).unwrap();
    assert_eq!(document["owner"], generation.as_str());
    assert_eq!(document["resources"].as_array().unwrap().len(), 1);
    assert_eq!(document["resources"][0]["kind"], "terminal");
}

#[test]
fn a_legacy_store_this_build_cannot_read_is_never_sealed() {
    for bytes in [
        b"{not-json".as_slice(),
        br#"{"schema_version":999,"records":[]}"#.as_slice(),
    ] {
        let dir = tempfile::tempdir().unwrap();
        // The archive creates the private directories a daemon start needs.
        let state = sharded_state(dir.path(), DaemonGeneration::new());
        let daemon = dir.path().join("daemon");
        let legacy = daemon.join("agents.json");
        std::fs::write(&legacy, bytes).unwrap();
        let before = std::fs::read(&legacy).unwrap();

        assert!(state.hydrate().is_err());
        // The legacy bytes stay exactly where they are: nothing is migrated,
        // renamed, or marked, so a fix or a rollback is still possible.
        assert_eq!(std::fs::read(&legacy).unwrap(), before);
        assert!(!daemon.join("runtime-migration.json").exists());
    }
}

#[test]
fn a_legacy_store_is_migrated_once_and_retired_in_place() {
    let dir = tempfile::tempdir().unwrap();
    let legacy_generation = DaemonGeneration::new();
    let state = sharded_state(dir.path(), DaemonGeneration::new());
    let daemon = dir.path().join("daemon");
    std::fs::write(
        daemon.join("terminals.json"),
        serde_json::to_vec(&terminal_truth(legacy_generation)).unwrap(),
    )
    .unwrap();

    let hydrated = state.hydrate().unwrap();
    let marker = hydrated.migration.unwrap().marker;
    assert_eq!(
        marker.schema,
        usagi_daemon::usecase::resources::durable::MIGRATION_SCHEMA
    );
    assert_eq!(marker.generations, vec![legacy_generation.as_str()]);
    // A legacy reservation cannot prove a child, so it is adopted as a
    // non-spawnable safe failure rather than as live runtime.
    assert_eq!(marker.unknown, 1);
    assert_eq!(hydrated.terminals.records.len(), 1);
    // The store is retired by rename, so its bytes stay inspectable while no
    // build reads them again — the migration is one way.
    assert!(!daemon.join("terminals.json").exists());
    assert!(daemon.join("terminals.json.migrated").exists());
    assert!(daemon.join("runtime-migration.json").exists());
    assert!(state.hydrate().unwrap().migration.is_none());
}

#[test]
fn a_record_that_leaves_the_owners_truth_is_fenced_and_still_counted() {
    let dir = tempfile::tempdir().unwrap();
    let generation = DaemonGeneration::new();
    let mut store = ShardedTerminalStore::new(sharded_state(dir.path(), generation));
    let truth = terminal_truth(generation);
    store.save(truth).unwrap();

    // A reserved record still owns a PTY reservation a cold transition would
    // destroy, so the lifecycle census counts it.
    let census = DurableResourceCensus {
        data_dir: dir.path().to_path_buf(),
    };
    assert_eq!(census.live().unwrap().terminals, 1);

    // Dropping it from the owner's truth cannot silently forget a live record:
    // it becomes unprovable and keeps its capacity instead.
    store.save(TerminalStoreSnapshot::default()).unwrap();
    let document: serde_json::Value =
        serde_json::from_slice(&shard_bytes(dir.path(), generation)).unwrap();
    assert_eq!(document["resources"][0]["state"], "ownership_unknown");
    assert_eq!(census.live().unwrap().terminals, 0);
}

#[test]
fn a_collection_pass_removes_the_shard_of_a_generation_nothing_retains() {
    let dir = tempfile::tempdir().unwrap();
    let old = DaemonGeneration::new();
    let record = reserved_terminal_record(old);
    let mut exited = record.clone();
    exited.state = usagi_daemon::usecase::terminal::TerminalRuntimeState::Exited;
    let mut store = ShardedTerminalStore::new(sharded_state(dir.path(), old));
    store
        .save(TerminalStoreSnapshot {
            records: vec![exited],
            ..TerminalStoreSnapshot::default()
        })
        .unwrap();
    assert!(shard_path(dir.path(), old).exists());

    let active = sharded_state(dir.path(), DaemonGeneration::new());
    let limits = shipping_retention_limits();
    let retained: BTreeSet<String> =
        std::iter::once(record.terminal.terminal_id.as_str()).collect();

    // While the active generation still answers for the record, its history
    // stays; once it does not, the whole document goes.
    assert_eq!(active.collect(&retained, &limits).unwrap().1, 0);
    assert!(shard_path(dir.path(), old).exists());
    assert_eq!(active.collect(&BTreeSet::new(), &limits).unwrap().1, 1);
    assert!(!shard_path(dir.path(), old).exists());
}

#[test]
fn a_failed_shard_write_is_a_refused_save_that_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let generation = DaemonGeneration::new();
    let mut store = ShardedTerminalStore::new(sharded_state(dir.path(), generation));
    store.save(terminal_truth(generation)).unwrap();
    let shards = dir.path().join("daemon").join("shards");
    let document = shard_path(dir.path(), generation);
    let preserved = std::fs::read(&document).unwrap();
    // An unwritable shard directory fails the swap after the document was read.
    let mut mode = std::fs::metadata(&shards).unwrap().permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut mode, 0o500);
    std::fs::set_permissions(&shards, mode).unwrap();

    let refused = store.save(terminal_truth(generation)).is_err();

    let mut mode = std::fs::metadata(&shards).unwrap().permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut mode, 0o700);
    std::fs::set_permissions(&shards, mode).unwrap();
    assert!(refused || std::fs::read(&document).unwrap() == preserved);
    assert_eq!(std::fs::read(&document).unwrap(), preserved);
    let leftovers: Vec<_> = std::fs::read_dir(&shards)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .filter(|name| name.to_string_lossy().contains(".tmp."))
        .collect();
    assert!(
        leftovers.is_empty(),
        "temp files left behind: {leftovers:?}"
    );
}

// ---------------------------------------------------------------- fence
//
// The generation fence the shipping accept loop now serves every connection
// through (#559). These tests drive the real presentation connection loop
// with the real `GenerationFence`, so what they fix is the *wiring*: the
// pure decisions are covered in `usagi_daemon::usecase::authority`.

/// A terminal owner that records what actually reached it. The fence's whole
/// job is to decide what does, so "the owner never saw it" is the only
/// statement of effect zero worth making.
#[derive(Default)]
struct FenceWitness {
    seen: Vec<TerminalAction>,
}

impl usagi_daemon::usecase::terminal_owner::TerminalOwner for FenceWitness {
    fn handle(
        &mut self,
        _context: usagi_daemon::usecase::terminal_owner::TerminalRequestContext,
        request: TerminalRequest,
    ) -> Result<
        usagi_daemon::usecase::terminal_owner::TerminalResponse,
        usagi_core::infrastructure::ipc::ProtocolError,
    > {
        let action = match request {
            TerminalRequest::Launch { .. } => TerminalAction::Launch,
            TerminalRequest::Inventory { .. } => TerminalAction::Inventory,
            TerminalRequest::Attach { .. } => TerminalAction::Attach,
            TerminalRequest::Resume { .. } => TerminalAction::Resume,
            TerminalRequest::Resync { .. } => TerminalAction::Resync,
            TerminalRequest::Input { .. } => TerminalAction::Input,
            TerminalRequest::InputOutcome { .. } => TerminalAction::InputOutcome,
            TerminalRequest::Resize { .. } => TerminalAction::Resize,
            TerminalRequest::Detach { .. } => TerminalAction::Detach,
            TerminalRequest::CompletedInventory { .. } => TerminalAction::CompletedInventory,
            TerminalRequest::Observe { .. } => TerminalAction::Observe,
            TerminalRequest::Dismiss { .. } => TerminalAction::Dismiss,
            TerminalRequest::ResumeTerminal { .. } => TerminalAction::ResumeTerminal,
            TerminalRequest::HistorySnapshot { .. } => TerminalAction::HistorySnapshot,
        };
        self.seen.push(action);
        Ok(usagi_daemon::usecase::terminal_owner::TerminalResponse::Detached)
    }

    fn disconnect(&mut self, _connection: ConnectionId) {}
}

/// The client hello a routing-capable peer sends.
fn fence_client_hello(capabilities: Vec<String>) -> usagi_core::infrastructure::ipc::ClientHello {
    use usagi_core::infrastructure::ipc::{
        ClientHello, ProtocolRange, TERMINAL_CHECKPOINT_REVISION, TERMINAL_WIRE_GENERATION,
    };
    ClientHello {
        client_id: usagi_core::infrastructure::ipc::ClientId(ClientId::new().as_str()),
        surface: None,
        connection_nonce: "fence".to_owned(),
        expected_daemon_generation: None,
        supported_protocols: vec![ProtocolRange {
            generation: TERMINAL_WIRE_GENERATION,
            min_revision: 0,
            max_revision: TERMINAL_CHECKPOINT_REVISION,
        }],
        capabilities,
        required_capabilities: Vec::new(),
        build: current_build(),
        workspace: Some(ClientWorkspace::Unbound),
        client_auth: None,
    }
}

/// Serve `requests` to one connection through `fence` and report each
/// response's outcome alongside what reached the terminal owner.
///
/// The bytes are a real hello frame plus real request envelopes, so the fence
/// is exercised exactly where production puts it: inside
/// `handle_connection_with_terminal_and`, ahead of both the terminal path and
/// the dispatch closure.
fn serve_through_fence(
    fence: &GenerationFence,
    hello: &usagi_core::infrastructure::ipc::ClientHello,
    requests: &[serde_json::Value],
) -> (
    Vec<usagi_core::infrastructure::ipc::ResponseOutcome>,
    Vec<TerminalAction>,
) {
    use usagi_core::infrastructure::ipc::{
        Bootstrap, DEFAULT_MAX_FRAME_BYTES, Envelope, EnvelopeKind, RequestId as WireRequestId,
        read_json_frame, write_json_frame,
    };
    let generation = ipc_generation();
    let protocol = usagi_daemon::presentation::ipc::server_protocol(
        generation.clone(),
        generation.0,
        current_build(),
        DaemonRecord::new(std::process::id()),
        String::new(),
    );
    // The version and generation every envelope must target are the ones the
    // handshake will settle on, so they are read from the same negotiation the
    // connection loop performs rather than assumed. An envelope that named a
    // different pair would be answered by the generation-mismatch branch,
    // which never reaches the fence.
    let negotiated = usagi_core::infrastructure::ipc::negotiate(hello, &protocol)
        .expect("the fence fixture's client must be admissible");
    let mut inbound = Vec::new();
    write_json_frame(
        &mut inbound,
        &Bootstrap::ClientHello(hello.clone()),
        DEFAULT_MAX_FRAME_BYTES,
    )
    .unwrap();
    for body in requests {
        write_json_frame(
            &mut inbound,
            &Envelope {
                protocol: negotiated.protocol,
                daemon_generation: negotiated.daemon_generation.clone(),
                kind: EnvelopeKind::Request {
                    request_id: WireRequestId(RequestId::new().as_str().clone()),
                    timeout_ms: None,
                    body: body.clone(),
                },
            },
            DEFAULT_MAX_FRAME_BYTES,
        )
        .unwrap();
    }

    let mut reader = std::io::Cursor::new(inbound);
    let mut outbound = Vec::new();
    let mut owner = FenceWitness::default();
    usagi_daemon::presentation::ipc::handle_connection_with_terminal_and(
        &mut reader,
        &mut outbound,
        &protocol,
        fence,
        &mut owner,
        &mut |request_id, _body, hello, _connection, _client| Envelope {
            protocol: hello.protocol,
            daemon_generation: hello.daemon_generation.clone(),
            kind: EnvelopeKind::Response {
                request_id,
                outcome: usagi_core::infrastructure::ipc::ResponseOutcome::Ok,
                body: serde_json::json!({"dispatched": true}),
            },
        },
    )
    .unwrap();

    let mut replies = std::io::Cursor::new(outbound);
    // The server hello is the first frame out; the responses follow it.
    assert!(matches!(
        read_json_frame::<Bootstrap>(&mut replies, DEFAULT_MAX_FRAME_BYTES).unwrap(),
        Some(Bootstrap::ServerHello(_))
    ));
    let mut outcomes = Vec::new();
    while let Some(envelope) =
        read_json_frame::<Envelope>(&mut replies, DEFAULT_MAX_FRAME_BYTES).unwrap()
    {
        let EnvelopeKind::Response { outcome, .. } = envelope.kind else {
            panic!("daemon replied with something other than a response");
        };
        outcomes.push(outcome);
    }
    (outcomes, owner.seen)
}

fn fence_in(role: GenerationRole) -> GenerationFence {
    GenerationFence {
        gate: AdmissionGate::new(DaemonGeneration::new(), role),
        ledger: Arc::new(RoutingLedger::new()),
    }
}

fn session_request() -> serde_json::Value {
    serde_json::json!({"kind": "session", "action": "list", "operation_id": "op", "payload": null})
}

fn attach_request() -> serde_json::Value {
    let terminal = usagi_core::domain::id::TerminalRef {
        daemon_generation: DaemonGeneration::new(),
        terminal_id: TerminalId::new(),
        workspace_id: WorkspaceId::new(),
        session_id: Some(SessionId::new()),
        worktree_id: WorktreeId::new(),
    };
    serde_json::to_value(DaemonRequest::Terminal {
        action: TerminalAction::Attach,
        payload: serde_json::to_value(TerminalRequest::Attach {
            terminal,
            geometry: None,
        })
        .unwrap(),
    })
    .unwrap()
}

/// The fence changes nothing for the one active generation this build runs:
/// every request a client sent before is still dispatched, and the terminal
/// owner still sees its own IO.
#[test]
fn an_active_generation_serves_every_request_through_its_fence_unchanged() {
    use usagi_core::infrastructure::ipc::ResponseOutcome;
    let fence = fence_in(GenerationRole::Active);
    let (outcomes, seen) = serve_through_fence(
        &fence,
        &fence_client_hello(vec![
            usagi_core::infrastructure::ipc::OWNER_GENERATION_ROUTING_CAPABILITY.to_owned(),
        ]),
        &[session_request(), attach_request()],
    );
    assert_eq!(outcomes.len(), 2);
    assert!(
        outcomes
            .iter()
            .all(|outcome| !matches!(outcome, ResponseOutcome::Error(_))),
        "{outcomes:?}"
    );
    assert_eq!(seen, vec![TerminalAction::Attach]);
    // Every lease the two requests took has been released, so a barrier
    // starting now would not wait on this connection.
    assert_eq!(fence.gate.outstanding(LeaseClass::ActiveControl), 0);
    assert_eq!(fence.gate.outstanding(LeaseClass::OwnerTerminal), 0);
}

/// The pair this fence exists for: once the role is `draining`, control is
/// refused with zero effect from the *next request onwards* — on a connection
/// that was admitted while the generation was still active — while IO on the
/// terminals it owns keeps being served.
#[test]
fn a_draining_generation_refuses_control_and_still_serves_its_own_terminals() {
    use usagi_core::infrastructure::ipc::{ErrorCode, ResponseOutcome};
    let fence = fence_in(GenerationRole::Active);
    fence.gate.close(LeaseClass::ActiveControl);
    fence.gate.await_drain(LeaseClass::ActiveControl).unwrap();
    fence.gate.enter_draining().unwrap();

    let (outcomes, seen) = serve_through_fence(
        &fence,
        &fence_client_hello(vec![
            usagi_core::infrastructure::ipc::OWNER_GENERATION_ROUTING_CAPABILITY.to_owned(),
        ]),
        &[session_request(), attach_request()],
    );
    match &outcomes[0] {
        ResponseOutcome::Error(error) => {
            assert_eq!(error.code, ErrorCode::GenerationRolledOver);
        }
        other => panic!("a draining generation admitted control work: {other:?}"),
    }
    assert!(
        !matches!(outcomes[1], ResponseOutcome::Error(_)),
        "{:?}",
        outcomes[1]
    );
    // Effect zero for the refused control request: the owner saw only the
    // terminal IO it owns.
    assert_eq!(seen, vec![TerminalAction::Attach]);
}

/// A retired generation admits nothing at all, terminal IO included, and the
/// terminal owner is never reached.
#[test]
fn a_retired_generation_admits_nothing_and_reaches_no_owner() {
    use usagi_core::infrastructure::ipc::{ErrorCode, ResponseOutcome};
    let fence = fence_in(GenerationRole::Active);
    fence.gate.close(LeaseClass::ActiveControl);
    fence.gate.close(LeaseClass::OwnerTerminal);
    fence.gate.enter_retired().unwrap();

    let (outcomes, seen) = serve_through_fence(
        &fence,
        &fence_client_hello(vec![
            usagi_core::infrastructure::ipc::OWNER_GENERATION_ROUTING_CAPABILITY.to_owned(),
        ]),
        &[session_request(), attach_request()],
    );
    assert_eq!(outcomes.len(), 2);
    for outcome in &outcomes {
        match outcome {
            ResponseOutcome::Error(error) => {
                assert_eq!(error.code, ErrorCode::GenerationRolledOver);
            }
            other => panic!("a retired generation admitted work: {other:?}"),
        }
    }
    assert!(seen.is_empty(), "{seen:?}");
}

/// The ledger half: a connection is recorded with the routing answer it
/// advertised, which is what decides whether a rollover may leave this
/// generation draining at all — a client that cannot address a draining owner
/// is counted as unsupported and blocks the rollover.
#[test]
fn the_fence_records_each_connections_routing_answer() {
    use usagi_daemon::presentation::ipc::ConnectionFence;
    let fence = fence_in(GenerationRole::Active);
    let routing = fence_client_hello(vec![
        usagi_core::infrastructure::ipc::OWNER_GENERATION_ROUTING_CAPABILITY.to_owned(),
    ]);
    let old_build = fence_client_hello(Vec::new());

    let (first, second) = (ConnectionId::new(), ConnectionId::new());
    fence.admitted(first, &routing).unwrap();
    fence.admitted(second, &old_build).unwrap();
    assert_eq!(fence.ledger.connections(), 2);
    assert_eq!(fence.ledger.unsupported(), 1);

    // The peer that could not address a draining owner has gone away, so it
    // stops blocking a rollover.
    fence.disconnected(second);
    assert_eq!(fence.ledger.connections(), 1);
    assert_eq!(fence.ledger.unsupported(), 0);
}

#[test]
fn a_connection_unblocked_after_commit_must_support_owner_routing() {
    use usagi_daemon::presentation::ipc::ConnectionFence;

    let fence = fence_in(GenerationRole::Active);
    fence.gate.close(LeaseClass::ActiveControl);
    fence.gate.await_drain(LeaseClass::ActiveControl).unwrap();
    fence.gate.enter_draining().unwrap();

    let refused = fence
        .admitted(ConnectionId::new(), &fence_client_hello(Vec::new()))
        .unwrap_err();
    assert_eq!(
        refused.code,
        usagi_core::infrastructure::ipc::ErrorCode::GenerationRolledOver
    );
    assert_eq!(fence.ledger.connections(), 0);

    fence
        .admitted(
            ConnectionId::new(),
            &fence_client_hello(vec![
                usagi_core::infrastructure::ipc::OWNER_GENERATION_ROUTING_CAPABILITY.to_owned(),
            ]),
        )
        .unwrap();
    assert_eq!(fence.ledger.connections(), 1);
}

/// The loop itself performs that pair: a connection is admitted before
/// handshake success and forgotten on every exit, so the ledger tracks live
/// connections rather than historical ones.
#[test]
fn serving_a_connection_admits_it_to_the_ledger_and_forgets_it_at_the_end() {
    let fence = fence_in(GenerationRole::Active);
    assert_eq!(fence.ledger.connections(), 0);
    serve_through_fence(
        &fence,
        &fence_client_hello(Vec::new()),
        &[session_request()],
    );
    assert_eq!(fence.ledger.connections(), 0);
}

/// A worker whose stream could not be duplicated is not retained: retirement
/// must never park on a thread it has no way to unblock.
#[test]
fn only_a_collectable_client_worker_is_retained() {
    let workers = ClientWorkers::new();
    // A refused worker's handle is consumed and dropped, so nothing can join
    // it afterwards — it is driven to completion *before* being handed over.
    // A worker thread still running writes coverage counters while the harness
    // dumps the profile, and that race reports lines other tests certainly
    // executed as unreached.
    let refused = std::thread::spawn(|| {});
    while !refused.is_finished() {
        std::thread::yield_now();
    }
    retain_client_worker(
        &workers,
        Err(std::io::Error::other("no descriptors")),
        refused,
    );
    assert_eq!(workers.outstanding(), 0);

    // The production-owned admission counter and worker set are injected
    // independently. Holding the permit inside the worker makes the two
    // observable lifetimes match the accept-loop contract without asking
    // the OS for a process-wide thread census.
    let pre_handshake = PreHandshakeAdmission::new(1);
    let permit = pre_handshake
        .try_admit()
        .expect("the incomplete handshake reserves the only permit");
    // Shaped exactly as the accept loop builds it: the retained half is a
    // duplicate of the *accepted* socket, and the worker parks on that same
    // socket armed with the retirement poll. `peer` stays open so nothing but
    // retirement can end the read.
    let (mut peer, accepted) = std::os::unix::net::UnixStream::pair().unwrap();
    let unblock = accepted.try_clone().map(AcceptedStream::new);
    let mut parked_stream = RetiringReader::new(
        accepted,
        unblock
            .as_ref()
            .expect("the accepted socket duplicates")
            .retirement(),
        Duration::from_millis(10),
    );
    let parked = std::thread::spawn(move || {
        let _permit = permit;
        // Parked exactly as a client worker is: blocked reading a frame that
        // never arrives.
        let mut byte = [0_u8; 1];
        let _ = parked_stream.read(&mut byte);
    });
    retain_client_worker(&workers, unblock, parked);
    assert_eq!(pre_handshake.in_flight(), 1);
    assert!(pre_handshake.try_admit().is_none());
    assert_eq!(workers.outstanding(), 1);

    // Retirement shuts the retained half down, which is what lets the join
    // return. A test that hung here would be reporting a real defect.
    let report = workers.retire();
    assert_eq!(report.joined, 1);
    assert!(report.is_clean(), "{report:?}");
    assert_eq!(pre_handshake.in_flight(), 0);
    assert_eq!(workers.outstanding(), 0);
    let mut byte = [0_u8; 1];
    assert_eq!(
        peer.read(&mut byte).unwrap(),
        0,
        "retirement closes the socket"
    );
}

/// Builds a reader parked on a socketpair nothing ever writes to, plus the
/// peer that keeps it open.
fn parked_reader(retired: &Arc<AtomicBool>) -> (std::os::unix::net::UnixStream, RetiringReader) {
    let (peer, accepted) = std::os::unix::net::UnixStream::pair().unwrap();
    let reader = RetiringReader::new(accepted, Arc::clone(retired), Duration::from_millis(5));
    (peer, reader)
}

/// The defect this exists for: `shutdown(2)` can return `Ok` for a duplicate
/// of an `AF_UNIX` socket without returning a peer parked in an indefinite
/// `recv` — and once the socket is in that state a receive timeout is not
/// honoured either. The worker must therefore stop on the flag alone, with no
/// socket wakeup of any kind: nothing here is ever written, closed or shut
/// down.
#[test]
fn a_retired_reader_stops_without_any_socket_wakeup() {
    let retired = Arc::new(AtomicBool::new(true));
    let (_peer, mut reader) = parked_reader(&retired);

    let mut byte = [0_u8; 1];
    assert_eq!(
        reader.read(&mut byte).unwrap(),
        0,
        "retirement reads as end of stream"
    );
}

/// The readiness wait is a retirement backstop, not an idle policy. The
/// reader is driven until it has actually parked across several waits —
/// observed, not assumed — and only then is a frame written; it must still be
/// served.
#[test]
fn a_live_reader_crosses_its_waits_and_still_serves_the_next_frame() {
    let retired = Arc::new(AtomicBool::new(false));
    let (mut peer, mut reader) = parked_reader(&retired);
    let timeouts = reader.timeouts();

    let served = std::thread::spawn(move || {
        let mut byte = [0_u8; 1];
        let read = reader.read(&mut byte).unwrap();
        (read, byte[0])
    });

    let deadline = Instant::now() + Duration::from_secs(10);
    while timeouts.load(Ordering::Acquire) < 3 {
        assert!(
            Instant::now() < deadline,
            "the reader never parked, so this run proves nothing about retrying"
        );
        std::thread::yield_now();
    }
    peer.write_all(b"f").unwrap();

    assert_eq!(served.join().unwrap(), (1, b'f'));
    assert!(!retired.load(Ordering::Acquire));
}

/// The retained half is what publishes the flag, so shutting it down is what
/// a parked worker observes — including through the ordinary socket wakeup.
#[test]
fn shutting_the_retained_half_down_stops_the_parked_reader() {
    let (_peer, accepted) = std::os::unix::net::UnixStream::pair().unwrap();
    let retained = AcceptedStream::new(accepted.try_clone().unwrap());
    let mut reader = RetiringReader::new(accepted, retained.retirement(), Duration::from_millis(5));
    retained.shutdown().unwrap();

    let mut byte = [0_u8; 1];
    assert_eq!(
        reader.read(&mut byte).unwrap(),
        0,
        "a retired worker stops on its own"
    );
}

/// A finished worker can stay in `ClientWorkers` until the next accept
/// triggers reaping. Its collection handle must not keep the accepted fd
/// open during that interval: a long-lived daemon otherwise accumulates one
/// descriptor for every historical short-lived client.
#[test]
fn worker_completion_closes_the_shared_retirement_descriptor_before_reaping() {
    let (mut peer, accepted) = std::os::unix::net::UnixStream::pair().unwrap();
    let retained = AcceptedStream::new(accepted);
    let completion = retained.clone();

    drop(ShutdownAcceptedStreamOnDrop(Some(completion)));

    let mut byte = [0_u8; 1];
    assert_eq!(peer.read(&mut byte).unwrap(), 0);
    assert!(retained.shutdown().is_ok(), "closing twice is idempotent");
}

#[test]
fn established_client_capacity_reaps_completion_but_refuses_live_workers() {
    let workers = ClientWorkers::new();
    let (mut peer, mut accepted) = std::os::unix::net::UnixStream::pair().unwrap();
    let retained = AcceptedStream::new(accepted.try_clone().unwrap());
    let completion = retained.clone();
    let worker = std::thread::spawn(move || {
        let _completion = ShutdownAcceptedStreamOnDrop(Some(completion));
        let mut byte = [0_u8; 1];
        let _ = accepted.read(&mut byte);
    });
    retain_client_worker(&workers, Ok(retained), worker);

    assert!(!client_connection_capacity_available(&workers, 1));
    peer.write_all(&[1]).unwrap();
    drop(peer);
    while workers.outstanding() != 0 && !client_connection_capacity_available(&workers, 1) {
        std::thread::yield_now();
    }
    assert!(client_connection_capacity_available(&workers, 1));
    assert_eq!(workers.outstanding(), 0);
}

#[test]
fn established_client_capacity_uses_the_process_descriptor_budget() {
    assert_eq!(client_connection_limit_from_nofile(32), 1);
    assert_eq!(client_connection_limit_from_nofile(256), 42);
    assert_eq!(client_connection_limit_from_nofile(2_560), 256);
    assert_eq!(client_connection_limit_from_nofile(u64::MAX), 256);
    assert_eq!(preferred_client_nofile_soft_limit(32, 256), 256);
    assert_eq!(
        preferred_client_nofile_soft_limit(256, 10_240),
        CLIENT_NOFILE_TARGET
    );
    assert_eq!(
        preferred_client_nofile_soft_limit(256, libc::RLIM_INFINITY),
        CLIENT_NOFILE_TARGET
    );
    assert_eq!(preferred_client_nofile_soft_limit(1_024, 10_240), 1_024);
}

#[test]
fn capacity_refusal_is_logged_once_per_saturated_interval() {
    let mut log = CapacityRefusalLog::default();
    assert!(log.should_record(false));
    assert!(!log.should_record(false));
    assert!(!log.should_record(true));
    assert!(log.should_record(false));
}

#[test]
fn periodic_failure_log_records_transitions_and_recovery() {
    let mut log = FailureTransitionLog::default();
    assert_eq!(log.changed(Some("first".into())), Some("first".into()));
    assert_eq!(log.changed(Some("first".into())), None);
    assert_eq!(log.changed(Some("second".into())), Some("second".into()));
    assert_eq!(log.changed(None), None);
    assert_eq!(log.changed(Some("second".into())), Some("second".into()));
}

#[test]
fn endpoint_probe_accepts_a_framed_refusal_but_not_transport_failure() {
    use usagi_core::infrastructure::ipc::ProtocolError;

    assert!(daemon_probe_result_is_reachable(&Ok(())));
    assert!(daemon_probe_result_is_reachable::<()>(&Err(
        ClientError::Protocol(ProtocolError::new(
            ErrorCode::ProtocolMismatch,
            "older daemon"
        ))
    )));
    assert!(!daemon_probe_result_is_reachable::<()>(&Err(
        ClientError::Unavailable("socket closed".into())
    )));
}

/// A hello names the daemon's build; a refusal answers without one; only a
/// transport failure is silence.
#[test]
fn an_endpoint_answer_keeps_the_build_only_from_a_completed_hello() {
    use usagi_core::infrastructure::ipc::ProtocolError;

    assert_eq!(
        endpoint_answer(Ok(current_build())),
        EndpointAnswer::Hello(current_build())
    );
    let refused = endpoint_answer(Err(ClientError::Protocol(ProtocolError::new(
        ErrorCode::ProtocolMismatch,
        "older daemon",
    ))));
    assert_eq!(refused, EndpointAnswer::Refused);
    assert!(refused.is_reachable());
    assert_eq!(refused.into_build(), None);
    let silent = endpoint_answer(Err(ClientError::Unavailable("socket closed".into())));
    assert!(!silent.is_reachable());
    assert_eq!(silent.into_build(), None);
}

/// A data directory that publishes no endpoint is unreachable, and the report
/// names this client's build beside any daemon build it observed.
#[test]
fn an_unpublished_endpoint_is_unreachable_and_an_observed_build_is_paired_with_this_client() {
    let dir = tempfile::tempdir().unwrap();
    assert!(!current_daemon_is_reachable(dir.path()));

    assert_eq!(build_observation(None), None);
    let mut daemon = current_build();
    daemon.version = "0.0.1".to_owned();
    assert_eq!(
        build_observation(Some(daemon.clone())),
        Some(BuildObservation {
            daemon,
            client: current_build(),
        })
    );
}

/// Only `start` against a live owner names the daemon's build without claiming
/// anything about the endpoint.
#[test]
fn only_start_against_a_live_owner_asks_for_the_daemon_build() {
    use usagi_core::domain::daemon::{DaemonState, StaleReason};

    assert!(build_probe_is_needed(
        &PresentationDaemonCommand::Start,
        DaemonState::Alive
    ));
    for state in [
        DaemonState::Absent,
        DaemonState::Unverified,
        DaemonState::Stale(StaleReason::OwnerGone),
    ] {
        assert!(!build_probe_is_needed(
            &PresentationDaemonCommand::Start,
            state
        ));
    }
    for command in [
        PresentationDaemonCommand::Status,
        PresentationDaemonCommand::Stop(TransitionMode::Planned),
        PresentationDaemonCommand::Serve(usagi_daemon::presentation::ServeRole::Active),
    ] {
        assert!(!build_probe_is_needed(&command, DaemonState::Alive));
    }
}

#[derive(Clone)]
struct ResponseDeadlineTestClock(Arc<AtomicU64>);

impl MonotonicClock for ResponseDeadlineTestClock {
    fn now_ms(&self) -> u64 {
        self.0.load(Ordering::SeqCst)
    }
}

#[derive(Default)]
struct ResponseWriteObservation {
    deadlines: Vec<Duration>,
    bytes: Vec<u8>,
}

struct PartialResponseConnection {
    clock: Arc<AtomicU64>,
    observation: Arc<Mutex<ResponseWriteObservation>>,
    max_write: usize,
    advance_ms: u64,
}

impl Read for PartialResponseConnection {
    fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
        unreachable!("the response adapter never reads from its writer half")
    }
}

impl Write for PartialResponseConnection {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let written = bytes.len().min(self.max_write);
        self.observation
            .lock()
            .unwrap()
            .bytes
            .extend_from_slice(&bytes[..written]);
        self.clock.fetch_add(self.advance_ms, Ordering::SeqCst);
        Ok(written)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl DeadlineConnection for PartialResponseConnection {
    fn set_read_deadline(&mut self, _: Duration) -> std::io::Result<()> {
        unreachable!("the response adapter never arms its writer half for reads")
    }

    fn set_write_deadline(&mut self, timeout: Duration) -> std::io::Result<()> {
        self.observation.lock().unwrap().deadlines.push(timeout);
        Ok(())
    }
}

struct ErrorResponseConnection {
    arm_failure: Option<std::io::ErrorKind>,
    write_fault: Option<std::io::ErrorKind>,
    flush_error: Option<std::io::ErrorKind>,
}

impl Read for ErrorResponseConnection {
    fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
        unreachable!("the response adapter never reads from its writer half")
    }
}

impl Write for ErrorResponseConnection {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        match self.write_fault {
            Some(kind) => Err(std::io::Error::new(kind, "write failed")),
            None => Ok(bytes.len()),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self.flush_error {
            Some(kind) => Err(std::io::Error::new(kind, "flush failed")),
            None => Ok(()),
        }
    }
}

impl DeadlineConnection for ErrorResponseConnection {
    fn set_read_deadline(&mut self, _: Duration) -> std::io::Result<()> {
        unreachable!("the response adapter never arms its writer half for reads")
    }

    fn set_write_deadline(&mut self, _: Duration) -> std::io::Result<()> {
        match self.arm_failure {
            Some(kind) => Err(std::io::Error::new(kind, "deadline failed")),
            None => Ok(()),
        }
    }
}

fn error_response_writer(
    deadline_error: Option<std::io::ErrorKind>,
    write_error: Option<std::io::ErrorKind>,
    flush_error: Option<std::io::ErrorKind>,
) -> EstablishedResponseWriter<ResponseDeadlineTestClock, ErrorResponseConnection> {
    EstablishedResponseWriter::new(
        ResponseDeadlineTestClock(Arc::new(AtomicU64::new(0))),
        ErrorResponseConnection {
            arm_failure: deadline_error,
            write_fault: write_error,
            flush_error,
        },
        100,
    )
}

fn response_deadline_writer(
    budget_ms: u64,
    max_write: usize,
    advance_ms: u64,
) -> (
    EstablishedResponseWriter<ResponseDeadlineTestClock, PartialResponseConnection>,
    Arc<Mutex<ResponseWriteObservation>>,
) {
    let clock = Arc::new(AtomicU64::new(0));
    let observation = Arc::new(Mutex::new(ResponseWriteObservation::default()));
    (
        EstablishedResponseWriter::new(
            ResponseDeadlineTestClock(Arc::clone(&clock)),
            PartialResponseConnection {
                clock,
                observation: Arc::clone(&observation),
                max_write,
                advance_ms,
            },
            budget_ms,
        ),
        observation,
    )
}

#[test]
fn established_response_partial_writes_share_one_absolute_frame_deadline() {
    let (mut writer, observation) = response_deadline_writer(100, 2, 20);
    let frame = [0, 0, 0, 4, b't', b'e', b's', b't'];

    writer.write_all(&frame).unwrap();
    writer.write_all(&frame).unwrap();

    let observation = observation.lock().unwrap();
    assert_eq!(observation.bytes, [frame, frame].concat());
    assert_eq!(
        observation.deadlines,
        [100, 80, 60, 40, 100, 80, 60, 40].map(Duration::from_millis)
    );
}

#[test]
fn established_response_deadline_expires_despite_partial_progress() {
    let (mut writer, observation) = response_deadline_writer(100, 2, 100);
    let frame = [0, 0, 0, 4, b't', b'e', b's', b't'];

    let error = writer.write_all(&frame).unwrap_err();

    assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
    let observation = observation.lock().unwrap();
    assert_eq!(observation.bytes, frame[..2]);
    assert_eq!(observation.deadlines, [Duration::from_millis(100)]);
}

#[test]
fn established_response_writer_covers_frame_and_transport_boundaries() {
    let mut progress = ResponseFrameProgress::default();
    progress.observe(&[0, 0, 0, 0, 0, 0, 0, 1, b'x']);
    assert!(progress.at_frame_start());

    let (mut writer, observation) = response_deadline_writer(100, 2, 0);
    assert_eq!(writer.write(&[]).unwrap(), 0);
    writer.flush().unwrap();
    assert_eq!(
        observation.lock().unwrap().deadlines,
        [] as [std::time::Duration; 0]
    );
    assert_eq!(writer.write(&[0]).unwrap(), 1);
    writer.flush().unwrap();
    assert_eq!(
        observation.lock().unwrap().deadlines,
        [Duration::from_millis(100), Duration::from_millis(100)]
    );

    let mut blocked = error_response_writer(None, Some(std::io::ErrorKind::WouldBlock), None);
    assert_eq!(
        blocked.write(&[0]).unwrap_err().kind(),
        std::io::ErrorKind::TimedOut
    );
    let mut broken = error_response_writer(None, Some(std::io::ErrorKind::BrokenPipe), None);
    assert_eq!(
        broken.write(&[0]).unwrap_err().kind(),
        std::io::ErrorKind::BrokenPipe
    );
    let mut unarmable =
        error_response_writer(Some(std::io::ErrorKind::PermissionDenied), None, None);
    assert_eq!(
        unarmable.write(&[0]).unwrap_err().kind(),
        std::io::ErrorKind::PermissionDenied
    );
    let mut blocked_flush = error_response_writer(None, None, Some(std::io::ErrorKind::WouldBlock));
    assert_eq!(
        blocked_flush.flush().unwrap_err().kind(),
        std::io::ErrorKind::TimedOut
    );
    let mut broken_flush = error_response_writer(None, None, Some(std::io::ErrorKind::BrokenPipe));
    assert_eq!(
        broken_flush.flush().unwrap_err().kind(),
        std::io::ErrorKind::BrokenPipe
    );
}

#[test]
fn census_fence_tracks_every_admitted_connection_until_disconnect() {
    use usagi_daemon::presentation::ipc::ConnectionFence as _;

    let temp = tempfile::tempdir().unwrap();
    let agent = empty_agent_runtime(DispatchStore::new(temp.path()));
    let (cleanup, inbox) = connection_cleanup_channel();
    let connection = ConnectionId::new();
    let fence = CensusConnectionFence {
        inner: &usagi_daemon::presentation::ipc::UnfencedConnection,
        cleanup: cleanup.clone(),
        peer_pid: 41,
        peer_ancestors: &[],
        expected_client_auth: Some("host-token"),
        human_authenticated: std::sync::atomic::AtomicBool::new(false),
        agent: Some(&agent),
    };

    let mut authed_hello = fence_client_hello(Vec::new());
    authed_hello.client_auth = Some("host-token".to_owned());
    fence.admitted(connection, &authed_hello).unwrap();
    assert_eq!(
        inbox.live(),
        (BTreeSet::from([connection]), BTreeSet::from([41]))
    );
    assert!(fence.admit(&serde_json::Value::Null).unwrap().is_none());

    // A peer without the host-client auth token is refused on privileged requests
    // even with empty ancestry (double-fork / setsid escape).
    let unauthed_fence = CensusConnectionFence {
        inner: &usagi_daemon::presentation::ipc::UnfencedConnection,
        cleanup: cleanup.clone(),
        peer_pid: 43,
        peer_ancestors: &[],
        expected_client_auth: Some("host-token"),
        human_authenticated: std::sync::atomic::AtomicBool::new(false),
        agent: Some(&agent),
    };
    let unauthed_connection = ConnectionId::new();
    unauthed_fence
        .admitted(unauthed_connection, &fence_client_hello(Vec::new()))
        .unwrap();
    assert_eq!(
        unauthed_fence
            .admit(&serde_json::json!({"kind": "terminal"}))
            .unwrap_err()
            .code,
        ErrorCode::PermissionDenied
    );
    unauthed_fence.disconnected(unauthed_connection);

    let without_agent = CensusConnectionFence {
        inner: &usagi_daemon::presentation::ipc::UnfencedConnection,
        cleanup: cleanup.clone(),
        peer_pid: 41,
        peer_ancestors: &[],
        expected_client_auth: None,
        human_authenticated: std::sync::atomic::AtomicBool::new(false),
        agent: None,
    };
    assert!(
        without_agent
            .admit(&serde_json::Value::Null)
            .unwrap()
            .is_none()
    );
    fence.disconnected(connection);
    assert_eq!(inbox.live(), (BTreeSet::new(), BTreeSet::new()));

    // A repeated disconnect is a no-op, and a dead cleanup worker never
    // turns disconnection into a producer failure or a wait.
    fence.disconnected(connection);
    drop(inbox);
    let after_worker = ConnectionId::new();
    cleanup.connected(after_worker, 42);
    cleanup.disconnected(after_worker);
}

#[test]
fn connection_cleanup_worker_converges_to_the_final_live_census() {
    let (disconnected, disconnects) = connection_cleanup_channel();
    let cleaned = Arc::new(Mutex::new(Vec::new()));
    let observed = Arc::clone(&cleaned);
    let first = ConnectionId::new();
    let second = ConnectionId::new();

    disconnected.connected(first, 41);
    disconnected.connected(second, 42);
    disconnected.disconnected(first);
    disconnected.disconnected(second);
    drop(disconnected);
    let worker = start_connection_cleanup_worker_with(disconnects, move |inbox| {
        observed.lock().unwrap().push(inbox.live());
    })
    .unwrap();
    worker.join().unwrap();

    assert_eq!(
        *cleaned.lock().unwrap(),
        vec![(BTreeSet::new(), BTreeSet::new())]
    );
}

#[test]
fn connection_cleanup_submission_does_not_wait_for_a_stalled_consumer() {
    let (disconnected, disconnects) = connection_cleanup_channel();
    let (entered, observed_entry) = mpsc::sync_channel(0);
    let (release, wait_for_release) = mpsc::sync_channel(0);
    let mut first_batch = true;
    let worker = start_connection_cleanup_worker_with(disconnects, move |_| {
        if first_batch {
            entered.send(()).unwrap();
            wait_for_release.recv().unwrap();
            first_batch = false;
        }
    })
    .unwrap();
    let initial = ConnectionId::new();
    disconnected.connected(initial, 40);
    disconnected.disconnected(initial);
    observed_entry.recv_timeout(Duration::from_secs(1)).unwrap();

    let producer = disconnected.clone();
    let (completion_notice, submission_complete) = mpsc::channel();
    let producer_worker = std::thread::spawn(move || {
        for _ in 0..=client_connection_limit() {
            let connection = ConnectionId::new();
            producer.connected(connection, 40);
            producer.disconnected(connection);
        }
        completion_notice.send(()).unwrap();
    });
    let submission = submission_complete.recv_timeout(Duration::from_secs(1));

    release.send(()).unwrap();
    producer_worker.join().unwrap();
    drop(disconnected);
    worker.join().unwrap();
    assert!(
        submission.is_ok(),
        "disconnect notification inherited cleanup backpressure"
    );
}

#[test]
fn inbox_query_errors_preserve_client_faults_and_hide_store_failures() {
    use usagi_core::infrastructure::ipc::ErrorCode;

    let invalid = map_inbox_query_error(&anyhow::anyhow!(
        "dispatch inbox cursor expired: earliest retained sequence is 7"
    ));
    assert_eq!(invalid.code, ErrorCode::InvalidArgument);
    assert!(invalid.message.contains("earliest retained sequence is 7"));
    for message in [
        "dispatch inbox ACK cursor is outside the published sequence range",
        "dispatch inbox page limit must be 1..=100",
    ] {
        assert_eq!(
            map_inbox_query_error(&anyhow::anyhow!(message)).code,
            ErrorCode::InvalidArgument
        );
    }
    let unavailable = map_inbox_query_error(&anyhow::anyhow!("disk secret"));
    assert_eq!(unavailable.code, ErrorCode::Unavailable);
    assert_eq!(unavailable.message, "dispatch inbox is unavailable");
}

/// The probe is a connection to a running daemon, so only the verbs that make a
/// claim about one may issue it. `serve` above all must not: the endpoint it
/// would reach is the one this very process is about to publish.
#[test]
fn only_a_verb_that_claims_a_running_daemon_pays_for_an_endpoint_probe() {
    use usagi_core::domain::daemon::{DaemonState, StaleReason};

    let claiming = [
        PresentationDaemonCommand::Status,
        PresentationDaemonCommand::Replace {
            operation: None,
            mode: TransitionMode::Planned,
        },
    ];
    for command in &claiming {
        assert!(
            endpoint_probe_is_needed(command, DaemonState::Alive),
            "{command:?} reports on a running daemon and must observe its endpoint"
        );
    }

    let silent = [
        PresentationDaemonCommand::Serve(usagi_daemon::presentation::ServeRole::Active),
        PresentationDaemonCommand::Serve(usagi_daemon::presentation::ServeRole::Standby),
        PresentationDaemonCommand::Start,
        PresentationDaemonCommand::Stop(TransitionMode::Planned),
        PresentationDaemonCommand::Stop(TransitionMode::Cold),
        // The remedy an unreachable daemon is told to run. It signals the owner
        // instead of asking it anything, and the refusal is never consulted, so
        // paying the probe here would only delay the one way out.
        PresentationDaemonCommand::Replace {
            operation: None,
            mode: TransitionMode::Cold,
        },
    ];
    for command in &silent {
        assert!(
            !endpoint_probe_is_needed(command, DaemonState::Alive),
            "{command:?} must not connect to a daemon it is not asking anything"
        );
    }

    // Without a live recorded owner there is nothing to reach, and a probe would
    // spend its whole ceiling proving the absence the record already proves.
    for state in [
        DaemonState::Absent,
        DaemonState::Unverified,
        DaemonState::Stale(StaleReason::OwnerGone),
        DaemonState::Stale(StaleReason::PidReused),
    ] {
        for command in &claiming {
            assert!(
                !endpoint_probe_is_needed(command, state),
                "{command:?} probed a {state:?} owner"
            );
        }
    }
}

/// A daemon that is merely busy answers on a later attempt, and reporting the
/// first refusal as silence would call it unreachable — which every reader of
/// this observation turns into "unusable".
#[test]
fn an_endpoint_probe_asks_every_attempt_before_reporting_silence() {
    // Answers immediately: one attempt, and nothing is waited for.
    let slept = Cell::new(0_u32);
    let mut attempts = 0_u32;
    assert_eq!(
        endpoint_observation_within(4, &|_| slept.set(slept.get() + 1), &mut || {
            attempts += 1;
            EndpointAnswer::Hello(current_build())
        }),
        (EndpointObservation::Answering, Some(current_build()))
    );
    assert_eq!((attempts, slept.get()), (1, 0));

    // Refuses twice, then answers: the earlier refusals were not proof. This is
    // the loaded-daemon case the whole retry exists for.
    let slept = Cell::new(0_u32);
    let mut attempts = 0_u32;
    assert_eq!(
        endpoint_observation_within(4, &|_| slept.set(slept.get() + 1), &mut || {
            attempts += 1;
            if attempts > 2 {
                EndpointAnswer::Refused
            } else {
                EndpointAnswer::Silent
            }
        }),
        // A refusal is an answer, but it names no build to report.
        (EndpointObservation::Answering, None)
    );
    assert_eq!((attempts, slept.get()), (3, 2));

    // Never answers: every attempt is spent, and the loop waits *between*
    // attempts only — a trailing sleep would delay the verdict for nothing.
    let slept = Cell::new(0_u32);
    let mut attempts = 0_u32;
    assert_eq!(
        endpoint_observation_within(4, &|_| slept.set(slept.get() + 1), &mut || {
            attempts += 1;
            EndpointAnswer::Silent
        }),
        (EndpointObservation::Silent, None)
    );
    assert_eq!((attempts, slept.get()), (4, 3));

    // The count is the bound, and the shipping one is more than the two a
    // wall-clock ceiling would have bought against a stalled hello.
    const { assert!(ENDPOINT_PROBE_ATTEMPTS > 2) }
    let mut attempts = 0_u32;
    assert_eq!(
        endpoint_observation_within(ENDPOINT_PROBE_ATTEMPTS, &|_| (), &mut || {
            attempts += 1;
            EndpointAnswer::Silent
        }),
        (EndpointObservation::Silent, None)
    );
    assert_eq!(attempts, ENDPOINT_PROBE_ATTEMPTS);
}

/// The record is the only place a stripped release binary says which worker
/// panicked, so the thread has to be in it — named or not.
#[test]
fn a_recorded_panic_names_the_thread_it_happened_on() {
    let named = panic_report(
        "assertion failed",
        "condvar.rs:130:9",
        Some("usagi-pr-refresh"),
        "0: frame",
        123,
        &current_build(),
    );
    assert!(
        named.contains("daemon panicked: assertion failed"),
        "{named}"
    );
    assert!(named.contains("\nthread: usagi-pr-refresh\n"), "{named}");
    assert!(named.contains("\nlocation: condvar.rs:130:9\n"), "{named}");
    assert!(named.ends_with("backtrace:\n0: frame"), "{named}");

    let anonymous = panic_report("boom", "somewhere", None, "", 123, &current_build());
    assert!(anonymous.contains("\nthread: <unnamed>\n"), "{anonymous}");
}

fn retain_unfinished_lifecycle(state_dir: &Path) -> usagi_core::domain::id::OperationId {
    use usagi_core::domain::session_lifecycle::{OperationJournal, OperationStatus};
    use usagi_core::infrastructure::store::lifecycle::DaemonLifecycleStore;
    let store = DaemonLifecycleStore::new(state_dir);
    let mut state = store.load().unwrap().unwrap();
    let operation_id = usagi_core::domain::id::OperationId::new();
    state.operations.push(OperationJournal {
        operation_id,
        owner_daemon_generation: usagi_core::domain::id::DaemonGeneration::new(),
        status: OperationStatus::Running,
        execution_attempt: 1,
        progress_revision: 1,
        semantic_key: "fixture unfinished session".to_owned(),
    });
    store
        .replace_if_revision(state.state_revision, &state)
        .unwrap();
    operation_id
}

fn finish_lifecycle_operation(state_dir: &Path, operation: usagi_core::domain::id::OperationId) {
    use usagi_core::domain::session_lifecycle::OperationStatus;
    use usagi_core::infrastructure::store::lifecycle::DaemonLifecycleStore;
    let store = DaemonLifecycleStore::new(state_dir);
    let mut state = store.load().unwrap().unwrap();
    state
        .operations
        .iter_mut()
        .find(|entry| entry.operation_id == operation)
        .unwrap()
        .status = OperationStatus::Succeeded;
    store
        .replace_if_revision(state.state_revision, &state)
        .unwrap();
}

#[test]
fn launch_audit_keeps_authenticated_caller_independent_of_reported_surface() {
    use usagi_core::domain::agent::{
        AgentClientSurface, AgentLaunchClient, AgentLaunchEntry, AgentLaunchSource, CallerRef,
    };
    let client = AgentLaunchClient {
        surface: Some(AgentClientSurface::Tui),
        client_id: "client".into(),
        connection_id: "connection".into(),
        request_id: "request".into(),
        peer_pid: 4321,
    };
    let caller = CallerRef {
        session_id: Some(SessionId::new()),
        agent_id: usagi_core::domain::id::AgentId::new(),
    };
    let operation = usagi_core::domain::id::OperationId::new();
    let context = dispatch::launch_context(
        AgentLaunchSource::Mcp,
        AgentLaunchEntry::AgentHandoff,
        Some(&client),
        Some(&caller),
        Some(operation),
    );
    assert_eq!(context.source, AgentLaunchSource::Mcp);
    assert_eq!(context.entrypoint, AgentLaunchEntry::AgentHandoff);
    assert_eq!(context.caller, Some(caller));
    assert_eq!(context.caller_operation_id, Some(operation));
    assert_eq!(context.client, Some(client));
    let legacy = dispatch::launch_context(
        AgentLaunchSource::Manual,
        AgentLaunchEntry::Agent,
        None,
        None,
        None,
    );
    assert_eq!(legacy.client, None);
    assert_eq!(legacy.caller_operation_id, None);
}

#[test]
fn workspace_attention_is_read_only_and_rejects_agent_credentials_and_unknown_tenants() {
    use usagi_core::domain::attention::WorkspaceAttention;
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().join("workspace");
    std::fs::create_dir(&root).unwrap();
    let sessions = Arc::new(Mutex::new(
        SessionRuntime::open_at(
            root.clone(),
            FileSessionLifecycle::new(&temporary.path().join("sessions")),
            temporary.path(),
            DaemonGeneration::new(),
            AlwaysSuccessfulGit,
            PermissiveSessionWorktreeIo,
        )
        .unwrap(),
    ));
    let before = sessions.lock().unwrap().snapshot().unwrap();
    let workspace = serde_json::from_value(before["workspace_id"].clone()).unwrap();
    let bound = bound_to(
        &temporary.path().join("tenants"),
        &root,
        Arc::clone(&sessions),
        workspace,
    );
    let agent = empty_agent_runtime(DispatchStore::new(temporary.path().join("dispatch")));
    let decisions = UserDecisionStore::new(temporary.path().join("decisions"));
    let call = |workspace, raw: &serde_json::Value| {
        super::attention::dispatch(
            &agent,
            &bound,
            &decisions,
            workspace,
            usagi_core::infrastructure::ipc::RequestId("attention".into()),
            raw,
            &session_test_hello(),
        )
    };
    let reply = call(workspace, &serde_json::json!({}));
    let EnvelopeKind::Response { outcome, body, .. } = reply.kind else {
        panic!("response expected")
    };
    assert_eq!(outcome, ResponseOutcome::Ok);
    let snapshot: WorkspaceAttention = serde_json::from_value(body).unwrap();
    assert_eq!(snapshot.workspace, workspace);
    assert_eq!(
        snapshot.items,
        [] as [usagi_core::domain::attention::AttentionItem; 0]
    );
    assert_eq!(sessions.lock().unwrap().snapshot().unwrap(), before);
    sessions
        .lock()
        .unwrap()
        .handle(
            usagi_core::infrastructure::ipc::SessionAction::Create,
            &usagi_core::domain::id::OperationId::new().to_string(),
            &serde_json::json!({"name":"observed"}),
        )
        .unwrap();
    let created = sessions.lock().unwrap().snapshot().unwrap();
    assert_eq!(created["sessions"].as_array().unwrap().len(), 1);
    assert!(matches!(
        call(workspace, &serde_json::json!({})).kind,
        EnvelopeKind::Response {
            outcome: ResponseOutcome::Ok,
            ..
        }
    ));
    let artifacts = root.join(".usagi/sessions/observed/artifacts");
    std::fs::create_dir_all(&artifacts).unwrap();
    std::fs::write(artifacts.join("report.md"), "answer").unwrap();
    std::fs::write(artifacts.join(".index.json"), r#"["report.md"]"#).unwrap();
    let reply = call(workspace, &serde_json::json!({"include_results":true}));
    let EnvelopeKind::Response { body, .. } = reply.kind else {
        panic!("response expected")
    };
    let snapshot: WorkspaceAttention = serde_json::from_value(body).unwrap();
    assert!(
        snapshot
            .items
            .iter()
            .any(|row| row.reason == "report.md" && !row.kind.needs_action())
    );
    assert_eq!(sessions.lock().unwrap().snapshot().unwrap(), created);
    for raw in [
        serde_json::json!({"caller_context":{}}),
        serde_json::json!({"_caller_credential":"secret"}),
    ] {
        assert!(
            matches!(call(workspace, &raw).kind, EnvelopeKind::Response { outcome: ResponseOutcome::Error(error), .. } if error.code == ErrorCode::PermissionDenied)
        );
    }
    assert!(
        matches!(call(WorkspaceId::new(), &serde_json::json!({})).kind, EnvelopeKind::Response { outcome: ResponseOutcome::Error(error), .. } if error.code == ErrorCode::OwnershipUnknown)
    );
}

#[test]
#[allow(clippy::too_many_lines)] // A single adopted tenant proves human scope and read-only inspection together.
fn terminal_output_search_enforces_human_scope_and_bounded_partial_snapshots() {
    use usagi_core::infrastructure::ipc::ProtocolError;
    use usagi_core::usecase::terminal_search::{
        MATCHES_MAX, SearchTerminalKind, TERMINALS_MAX, WorkspaceOutputSearch,
    };
    let temporary = tempfile::tempdir().unwrap();
    let root = temporary.path().join("workspace");
    std::fs::create_dir(&root).unwrap();
    let generation = DaemonGeneration::new();
    let sessions = Arc::new(Mutex::new(
        SessionRuntime::open_at(
            root.clone(),
            FileSessionLifecycle::new(&temporary.path().join("sessions")),
            temporary.path(),
            generation,
            AlwaysSuccessfulGit,
            PermissiveSessionWorktreeIo,
        )
        .unwrap(),
    ));
    let before = sessions.lock().unwrap().snapshot().unwrap();
    let workspace = serde_json::from_value(before["workspace_id"].clone()).unwrap();
    let bound = bound_to(
        &temporary.path().join("tenants"),
        &root,
        Arc::clone(&sessions),
        workspace,
    );
    let agent = empty_agent_runtime(DispatchStore::new(temporary.path().join("dispatch")));
    let (pty, _observations) = DaemonPty::new(
        Arc::new(TerminalPipelineMetrics::default()),
        Arc::new(SpawnedChildren::default()),
        Arc::new(ShutdownRequest::new()),
    );
    let mut record = reserved_terminal_record(generation);
    record.terminal.workspace_id = workspace;
    record.operation.workspace_id = workspace;
    record.launch.request.scope.workspace_id = workspace;
    let reference = record.terminal.clone();
    let terminal = Arc::new(Mutex::new(
        GenericTerminalRuntime::from_snapshot(
            generation,
            TrustedLoginShell {
                profile: LoginShellProfile::new(BTreeMap::new(), root.clone()),
                environment: None,
                workspaces: None,
                workspace_root: root,
            },
            ShardedTerminalStore::new(sharded_state(temporary.path(), generation)),
            pty,
            SharedTerminalScopeResolver(Arc::clone(&bound.workspaces)),
            TerminalStoreSnapshot {
                records: vec![record],
                ..TerminalStoreSnapshot::default()
            }
            .reconcile_after_daemon_restart()
            .unwrap()
            .0,
        )
        .unwrap(),
    ));
    let call = |workspace, query, raw: &serde_json::Value| {
        super::terminal_search::dispatch(
            &agent,
            &terminal,
            &bound,
            workspace,
            query,
            None,
            usagi_core::infrastructure::ipc::RequestId("search".into()),
            raw,
            &session_test_hello(),
        )
    };
    let reply = call(workspace, "error", &serde_json::json!({}));
    let EnvelopeKind::Response { outcome, body, .. } = reply.kind else {
        panic!()
    };
    assert_eq!(outcome, ResponseOutcome::Ok);
    let result: WorkspaceOutputSearch = serde_json::from_value(body).unwrap();
    assert_eq!(result.workspace, workspace);
    assert!(result.terminals[0].unavailable);
    assert_eq!(sessions.lock().unwrap().snapshot().unwrap(), before);
    for (id, query, raw, code) in [
        (
            workspace,
            "error",
            serde_json::json!({"caller_context":{}}),
            ErrorCode::PermissionDenied,
        ),
        (
            workspace,
            "error",
            serde_json::json!({"_caller_credential":"secret"}),
            ErrorCode::PermissionDenied,
        ),
        (
            workspace,
            "",
            serde_json::json!({}),
            ErrorCode::InvalidArgument,
        ),
        (
            WorkspaceId::new(),
            "error",
            serde_json::json!({}),
            ErrorCode::OwnershipUnknown,
        ),
    ] {
        assert!(
            matches!(call(id, query, &raw).kind, EnvelopeKind::Response { outcome: ResponseOutcome::Error(error), .. } if error.code == code)
        );
    }
    assert!(
        super::terminal_search::inspect(&agent, &terminal, &reference, SearchTerminalKind::Agent)
            .is_err()
    );
    let mut screen = usagi_core::usecase::vt_screen::VtScreen::new(2, 200);
    screen.advance("x".repeat(200).as_bytes());
    let mut reads = 0;
    let result = super::terminal_search::collect(
        workspace,
        "x",
        None,
        vec![(reference.clone(), SearchTerminalKind::Agent); TERMINALS_MAX + 2],
        |reference, _| {
            reads += 1;
            if reads == 1 {
                return Err(ProtocolError::new(
                    ErrorCode::Unavailable,
                    "terminal exited during search",
                ));
            }
            Ok(usagi_daemon::usecase::terminal::Snapshot {
                terminal: reference.clone(),
                revision: 1,
                base_offset: 0,
                output_offset: 200,
                geometry: Geometry { rows: 2, cols: 200 },
                replay: vec![],
                screen: Box::new(screen.checkpoint()),
                exited: Some(0),
            })
        },
    );
    assert_eq!(reads, 2);
    assert_eq!(result.omitted_terminals, 2);
    assert!(result.terminals[0].unavailable);
    assert_eq!(result.terminals[1].matches.len(), MATCHES_MAX);
    assert!(result.terminals[1].exited);
    assert!(result.terminals[2].limited);
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _lock = terminal.lock().unwrap();
        panic!("poison fixture");
    }));
    assert!(
        matches!(call(workspace, "x", &serde_json::json!({})).kind, EnvelopeKind::Response { outcome: ResponseOutcome::Error(error), .. } if error.code == ErrorCode::Unavailable)
    );
    assert_eq!(
        super::terminal_search::inspect(
            &agent,
            &terminal,
            &reference,
            SearchTerminalKind::Terminal
        )
        .unwrap_err()
        .code,
        ErrorCode::Unavailable
    );
    let poisoned = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _lock = agent.lock().unwrap();
        panic!("agent owner poison fixture");
    }));
    assert!(poisoned.is_err());
    assert_eq!(
        super::terminal_search::inspect(&agent, &terminal, &reference, SearchTerminalKind::Agent)
            .unwrap_err()
            .code,
        ErrorCode::Unavailable
    );
    assert!(
        matches!(call(workspace, "x", &serde_json::json!({})).kind, EnvelopeKind::Response { outcome: ResponseOutcome::Error(error), .. } if error.code == ErrorCode::Unavailable)
    );
}

#[test]
fn terminal_search_filters_session_before_shared_budgets_and_echoes_scope() {
    use usagi_core::domain::id::{DaemonGeneration, TerminalId, TerminalRef, WorktreeId};
    use usagi_core::usecase::terminal_search::{SearchTerminalKind, TERMINALS_MAX};
    let workspace = WorkspaceId::new();
    let session = SessionId::new();
    let reference = TerminalRef {
        workspace_id: workspace,
        session_id: None,
        daemon_generation: DaemonGeneration::new(),
        terminal_id: TerminalId::new(),
        worktree_id: WorktreeId::new(),
    };
    let mut targets = vec![(reference.clone(), SearchTerminalKind::Terminal); TERMINALS_MAX + 2];
    let wanted = TerminalRef {
        session_id: Some(session),
        ..reference
    };
    targets.push((wanted.clone(), SearchTerminalKind::Agent));
    let mut inspected = vec![];
    let result = super::terminal_search::collect(
        workspace,
        "needle",
        Some(session),
        targets,
        |reference, _| {
            inspected.push(reference.clone());
            Err(usagi_core::infrastructure::ipc::ProtocolError::new(
                usagi_core::infrastructure::ipc::ErrorCode::Unavailable,
                "fixture",
            ))
        },
    );
    assert_eq!(inspected, vec![wanted.clone()]);
    assert_eq!(result.session, Some(session));
    assert_eq!(result.omitted_terminals, 0);
    assert_eq!(result.terminals[0].terminal, wanted);
}

#[test]
fn terminal_search_scope_wire_field_is_optional_and_roundtrips() {
    use usagi_core::infrastructure::ipc::DaemonRequest;
    use usagi_core::usecase::terminal_search::WorkspaceOutputSearch;
    let workspace = WorkspaceId::new();
    let session = SessionId::new();
    for selected in [None, Some(session)] {
        let request = DaemonRequest::SearchTerminalOutput {
            workspace,
            query: "needle".into(),
            session: selected,
        };
        let json = serde_json::to_value(&request).unwrap();
        assert_eq!(
            serde_json::from_value::<DaemonRequest>(json.clone()).unwrap(),
            request
        );
        if selected.is_none() {
            assert!(json.get("session").is_none());
        }
    }
    let legacy = serde_json::json!({"workspace": workspace, "query": "needle", "terminals": [], "omitted_terminals": 0});
    assert_eq!(
        serde_json::from_value::<WorkspaceOutputSearch>(legacy)
            .unwrap()
            .session,
        None
    );
}

#[test]
fn session_lineage_requires_a_valid_available_session_and_parent_id() {
    use serde_json::json;
    let session = SessionId::new();
    let parent = SessionId::new();
    let available = json!({"name": "child", "lifecycle": "available", "session_id": session});
    for snapshot in [
        json!({}),
        json!({"sessions": {}}),
        json!({"sessions": []}),
        json!({"sessions": [{"name": "child", "lifecycle": "removed", "session_id": session}]}),
        json!({"sessions": [{"name": "child", "lifecycle": "available"}]}),
        json!({"sessions": [{"name": "child", "lifecycle": "available", "session_id": "invalid"}]}),
        json!({"sessions": [{"name": "child", "lifecycle": "available", "session_id": session, "parent_session_id": "invalid"}]}),
    ] {
        assert_eq!(available_worktree(&snapshot, session), None);
        assert_eq!(dispatch::session_lineage_by_name(&snapshot, "child"), None);
    }
    for parent_value in [json!(null), json!(parent)] {
        let mut row = available.clone();
        row["parent_session_id"] = parent_value.clone();
        assert_eq!(
            dispatch::session_lineage_by_name(&json!({"sessions": [row]}), "child"),
            Some((session, serde_json::from_value(parent_value).unwrap()))
        );
    }
    assert_eq!(
        dispatch::session_lineage_by_name(&json!({"sessions": [available]}), "child"),
        Some((session, None))
    );
}

#[test]
fn attached_client_workspace_selects_canonical_root_or_keeps_fallback() {
    let dir = tempfile::tempdir().unwrap();
    let canonical = paths::canonical_workspace_root(dir.path()).unwrap();
    let fallback = ClientWorkspace::Bound {
        root: "/fallback".to_owned(),
    };
    assert_eq!(
        attached_client_workspace(None, fallback.clone()).unwrap(),
        fallback
    );
    assert_eq!(
        attached_client_workspace(Some(dir.path()), fallback.clone()).unwrap(),
        ClientWorkspace::Selected {
            root: paths::wire_workspace_root(canonical),
        }
    );
    assert!(attached_client_workspace(Some(&dir.path().join("missing")), fallback).is_err());
}

#[test]
fn broker_socket_endpoint_requires_an_owned_0600_unix_socket() {
    use std::os::unix::fs::PermissionsExt as _;

    let temp = tempfile::TempDir::new_in("/tmp").unwrap();
    let regular = temp.path().join("regular");
    std::fs::write(&regular, b"not a socket").unwrap();
    assert_eq!(
        broker::verify_broker_socket_endpoint(&regular)
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::PermissionDenied
    );

    let sock = temp.path().join("broker.sock");
    let _listener = std::os::unix::net::UnixListener::bind(&sock).unwrap();
    std::fs::set_permissions(&sock, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(
        broker::verify_broker_socket_endpoint(&sock)
            .unwrap_err()
            .kind(),
        std::io::ErrorKind::PermissionDenied
    );

    std::fs::set_permissions(&sock, std::fs::Permissions::from_mode(0o600)).unwrap();
    broker::verify_broker_socket_endpoint(&sock).unwrap();
}

#[test]
fn sandbox_tmpdir_ignores_system_temp_and_missing_directories() {
    use std::ffi::OsStr;

    assert_eq!(secure_path::resolve_sandbox_tmpdir(None), None);
    for ignored in ["/tmp", "/var/tmp", "/definitely/missing/tmpdir"] {
        assert_eq!(
            secure_path::resolve_sandbox_tmpdir(Some(OsStr::new(ignored))),
            None,
            "{ignored} must not become a sandbox writable root"
        );
    }
    // A directory another user owns is never a private temp directory. Root
    // owns `/usr` as well, so the claim only holds for an unprivileged run.
    if unsafe { libc::geteuid() } != 0 {
        assert_eq!(
            secure_path::resolve_sandbox_tmpdir(Some(OsStr::new("/usr"))),
            None
        );
    }
    std::fs::create_dir_all("target").unwrap();
    let owned = tempfile::tempdir_in("target").unwrap();
    assert_eq!(
        secure_path::resolve_sandbox_tmpdir(Some(owned.path().as_os_str())),
        Some(owned.path().canonicalize().unwrap())
    );
}

#[test]
fn root_git_common_dir_policy_covers_every_repository_of_a_multi_repo_workspace() {
    std::fs::create_dir_all("target").unwrap();
    // A workspace that holds no repository has no Git authority to protect.
    let plain = tempfile::tempdir_in("target").unwrap();
    assert_eq!(
        agent_provisioning::root_git_common_dirs(plain.path()),
        Ok(Vec::new())
    );
    assert!(
        validate_root_git_common_dir_policy(plain.path(), DefaultModel::Claude, None, None, None)
            .is_ok()
    );
    // A root that is not a directory is refused, never treated as "no Git".
    let file = tempfile::NamedTempFile::new_in("target").unwrap();
    assert_eq!(
        agent_provisioning::root_git_common_dirs(file.path()),
        Err(())
    );
    assert_eq!(
        agent_provisioning::root_git_common_dirs(&plain.path().join("missing")),
        Err(())
    );

    // Every child repository of a Multi-Repo workspace is protected: one whose
    // Git common directory sits in a writable area refuses the whole launch.
    let workspace = tempfile::tempdir_in("target").unwrap();
    let external = tempfile::tempdir_in("target").unwrap();
    std::fs::create_dir_all(workspace.path().join("core/.git")).unwrap();
    let linked_admin = external.path().join("worktrees/infra");
    std::fs::create_dir_all(&linked_admin).unwrap();
    std::fs::write(linked_admin.join("commondir"), "../..\n").unwrap();
    std::fs::create_dir_all(workspace.path().join("group/infra")).unwrap();
    std::fs::write(
        workspace.path().join("group/infra/.git"),
        format!("gitdir: {}\n", linked_admin.display()),
    )
    .unwrap();
    // The backlink makes `group/infra` a valid linked worktree. Session effects
    // skip it, but its common directory is the one outside the workspace.
    let infra_marker = workspace
        .path()
        .join("group/infra/.git")
        .canonicalize()
        .unwrap();
    std::fs::write(
        linked_admin.join("gitdir"),
        format!("{}\n", infra_marker.display()),
    )
    .unwrap();
    assert!(usagi_core::infrastructure::git::is_linked_worktree(
        &workspace.path().join("group/infra")
    ));
    let core = workspace.path().join("core/.git").canonicalize().unwrap();
    let infra = external.path().canonicalize().unwrap();
    assert_eq!(
        agent_provisioning::root_git_common_dirs(workspace.path()),
        Ok(vec![core, infra.clone()])
    );
    assert!(
        validate_root_git_common_dir_policy(
            workspace.path(),
            DefaultModel::Claude,
            None,
            None,
            None
        )
        .is_ok()
    );
    for tmpdir in [workspace.path().canonicalize().unwrap(), infra] {
        assert!(
            validate_root_git_common_dir_policy(
                workspace.path(),
                DefaultModel::Claude,
                Some(&tmpdir),
                None,
                None,
            )
            .is_err(),
            "a writable {tmpdir:?} covers a child repository's Git common directory"
        );
    }
    // The `$HOME` state root and the global config family are checked against
    // every child repository as well.
    let home = tempfile::tempdir_in("target").unwrap();
    let home_path = home.path().canonicalize().unwrap();
    std::fs::create_dir_all(home_path.join(".claude/repo/.git")).unwrap();
    assert!(
        validate_root_git_common_dir_policy(
            &home_path.join(".claude"),
            DefaultModel::Claude,
            None,
            Some(&home_path),
            None,
        )
        .is_err()
    );
    std::fs::create_dir_all(home_path.join(".claude.json.d/repo/.git")).unwrap();
    assert!(
        validate_root_git_common_dir_policy(
            &home_path.join(".claude.json.d"),
            DefaultModel::Claude,
            None,
            Some(&home_path),
            None,
        )
        .is_err()
    );
}

#[test]
fn doctor_repair_recovers_inaccessible_dirs_and_corrupt_records() {
    use std::os::unix::fs::PermissionsExt as _;

    let temp = tempfile::TempDir::new_in("/tmp").unwrap();
    let data_dir = temp.path().join("data");
    let daemon_dir = data_dir.join("daemon");
    let generations_dir = daemon_dir.join("generations");
    let gen_dir = generations_dir.join("gen-stale");
    std::fs::create_dir_all(&gen_dir).unwrap();
    let sock_path = gen_dir.join("sock");
    let listener = std::os::unix::net::UnixListener::bind(&sock_path).unwrap();
    drop(listener);
    std::fs::set_permissions(&generations_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::set_permissions(&gen_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::set_permissions(&sock_path, std::fs::Permissions::from_mode(0o600)).unwrap();
    let settings_path = data_dir.join("settings.json");
    let current_path = daemon_dir.join("current.json");
    let record_path = daemon_dir.join("daemon.json");
    std::fs::write(&settings_path, b"{}").unwrap();
    std::fs::write(&current_path, b"not-valid-json").unwrap();
    std::fs::write(&record_path, b"not-valid-json").unwrap();

    // Make settings.json 0000 and daemon_dir 0300 so OpenOptions::read fails with PermissionDenied.
    std::fs::set_permissions(&settings_path, std::fs::Permissions::from_mode(0o000)).unwrap();
    std::fs::set_permissions(&current_path, std::fs::Permissions::from_mode(0o644)).unwrap();
    std::fs::set_permissions(&daemon_dir, std::fs::Permissions::from_mode(0o300)).unwrap();

    repair_non_lifecycle_doctor_state(&data_dir);

    assert_eq!(
        std::fs::metadata(&daemon_dir).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        std::fs::metadata(&settings_path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    assert!(!current_path.exists());
    assert!(!record_path.exists());
    assert!(!sock_path.exists());
}

#[test]
fn doctor_repair_keeps_a_live_owner_record_and_skips_symlinked_nodes() {
    use std::os::unix::fs::PermissionsExt as _;

    let temp = tempfile::TempDir::new_in("/tmp").unwrap();
    let data = temp.path().join("data");
    let daemon = data.join("daemon");
    std::fs::create_dir_all(&daemon).unwrap();
    for dir in [&data, &daemon] {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let store = DaemonRecordStore::new(FsRecordFile {
        path: daemon.join("daemon.json"),
    });
    // The record names this very process with its exact start identity, so the
    // owner is provably alive: repair must neither clear it nor sweep around it.
    let identity = ExactProcessControl
        .process_start_identity(std::process::id())
        .unwrap();
    let record = DaemonRecord::identified(std::process::id(), identity);
    store.save(&record).unwrap();

    // A symlinked settings file is never followed: its target keeps its mode.
    let target = temp.path().join("settings-target.json");
    std::fs::write(&target, b"{}").unwrap();
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644)).unwrap();
    std::os::unix::fs::symlink(&target, data.join("settings.json")).unwrap();

    repair_non_lifecycle_doctor_state(&data);

    assert_eq!(store.load().unwrap(), Some(record));
    assert_eq!(
        std::fs::metadata(&target).unwrap().permissions().mode() & 0o777,
        0o644
    );
}

#[test]
fn doctor_repair_retires_a_stale_record_and_a_locator_whose_endpoint_is_gone() {
    use std::mem::ManuallyDrop;

    let directory = tempfile::tempdir_in("/tmp").unwrap();
    let data = directory.path();
    let daemon = data.join("daemon");
    let mut listener = ManuallyDrop::new(SecureUnixListener::bind(data, ipc_generation()).unwrap());
    let socket = daemon.join(&listener.locator().endpoint);
    let current = daemon.join("current.json");
    std::fs::remove_file(&socket).unwrap();
    // The locator itself is intact; only its endpoint is unreachable.
    assert!(read_locator(&daemon).is_ok());
    // The record names a process that no longer exists.
    let record = daemon.join("daemon.json");
    DaemonRecordStore::new(FsRecordFile {
        path: record.clone(),
    })
    .save(&DaemonRecord::identified(2_000_000_000, "not-present"))
    .unwrap();

    repair_non_lifecycle_doctor_state(data);

    assert!(!current.exists());
    assert!(!record.exists());
    // SAFETY: the listener was not moved or dropped; cleanup is idempotent.
    unsafe { ManuallyDrop::drop(&mut listener) };
}

#[test]
fn doctor_repair_reclaims_an_unobservable_record_under_the_instance_lock() {
    use std::os::unix::fs::PermissionsExt as _;

    let temp = tempfile::TempDir::new_in("/tmp").unwrap();
    let data = temp.path().join("data");
    let daemon = data.join("daemon");
    std::fs::create_dir_all(&daemon).unwrap();
    for dir in [&data, &daemon] {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let store = DaemonRecordStore::new(FsRecordFile {
        path: daemon.join("daemon.json"),
    });
    // A legacy record carries no process start identity, so its pid cannot be
    // tied to a process even though this one is running. No signal is sent; the
    // instance lock repair holds is what proves no active daemon owns it.
    store.save(&DaemonRecord::new(std::process::id())).unwrap();

    repair_non_lifecycle_doctor_state(&data);

    assert_eq!(store.load().unwrap(), None);
}

#[test]
fn doctor_repair_retires_an_intact_locator_that_no_record_owns() {
    use std::mem::ManuallyDrop;

    let directory = tempfile::tempdir_in("/tmp").unwrap();
    let data = directory.path();
    let daemon = data.join("daemon");
    let mut listener = ManuallyDrop::new(SecureUnixListener::bind(data, ipc_generation()).unwrap());
    let socket = daemon.join(&listener.locator().endpoint);
    // No daemon record exists, so stale recovery has no owner to reclaim. The
    // readable locator is retired socket-first rather than removed on its own.
    assert!(read_locator(&daemon).is_ok());
    assert!(!daemon.join("daemon.json").exists());

    repair_non_lifecycle_doctor_state(data);

    assert!(!socket.exists());
    assert!(!daemon.join("current.json").exists());
    // SAFETY: the listener was not moved or dropped; cleanup is idempotent.
    unsafe { ManuallyDrop::drop(&mut listener) };
}

// Exercises live Agent + generic terminal checkpoint persistence, GC, worker tick/flush, and restore_plan dispatch against one tenant fixture.
#[allow(clippy::too_many_lines)]
#[test]
fn restore_plan_dispatch_and_screen_checkpoint_runtime_cover_live_and_error_paths() {
    use usagi_core::domain::id::{ConnectionId, OperationId};
    use usagi_core::infrastructure::ipc::{
        AgentLaunchIntent, GenerationRole, ProtocolLimits, ProtocolVersion, ServerHello,
    };
    use usagi_daemon::usecase::agent_ipc::{ResolvedAgentScope, ScopeResolveError};
    use usagi_daemon::usecase::claude::{ClaudeAdapter, ClaudeProvision, ClaudeProvisioner};
    use usagi_daemon::usecase::runtime::{ProvisionContext, SpawnProvision};
    use usagi_daemon::usecase::screen_checkpoint::HistoryCheckpointReader as _;
    use usagi_daemon::usecase::terminal_owner::TerminalResponse;

    struct StubClaudeProvisioner(PathBuf);
    impl ClaudeProvisioner for StubClaudeProvisioner {
        fn provision(
            &mut self,
            _context: &ProvisionContext,
        ) -> Result<ClaudeProvision, usagi_daemon::usecase::claude::ClaudeProvisionFailure>
        {
            Ok(ClaudeProvision {
                working_directory: self.0.clone(),
                environment_allowlist: std::collections::BTreeSet::new(),
                spawn: SpawnProvision::new(BTreeMap::new(), vec!["/bin/true".to_owned()]),
            })
        }
    }

    struct FixedScopeResolver {
        workspace: WorkspaceId,
        worktree_id: WorktreeId,
        working_directory: PathBuf,
    }
    impl SessionScopeResolver for FixedScopeResolver {
        fn resolve_available_scope(
            &self,
            workspace: WorkspaceId,
            session: Option<SessionId>,
        ) -> Result<ResolvedAgentScope, ScopeResolveError> {
            if workspace == self.workspace && session.is_none() {
                Ok(ResolvedAgentScope {
                    worktree_id: self.worktree_id,
                    working_directory: self.working_directory.clone(),
                })
            } else {
                Err(ScopeResolveError::Unavailable)
            }
        }
    }

    assert_eq!(
        dispatch::daemon_request_surface(&serde_json::json!({ "kind": "restore_plan" })),
        "restore_plan"
    );
    assert_eq!(restore_plan::unavailable(()).code, ErrorCode::Unavailable);

    let temporary = tempfile::tempdir_in("/tmp").unwrap();
    let data = temporary.path().join("data");
    let workspace_dir = temporary.path().join("workspace");
    std::fs::create_dir_all(&workspace_dir).unwrap();
    let daemon_dir = data.join("daemon");
    ensure_private_dir_all(&daemon_dir).unwrap();
    let root = paths::canonical_workspace_root(&workspace_dir).unwrap();
    let generation = DaemonGeneration::new();
    let tenants = Arc::new(TenantRegistry::new(
        daemon_dir,
        FileWorkspaceFences {
            singleton: None,
            pid: std::process::id(),
        },
        SystemTenantOpener {
            data_home: data.clone(),
            generation,
        },
        DEFAULT_TENANT_LIMIT,
    ));
    let tenant = tenants.adopt(&root).unwrap();
    let snapshot = tenant.runtime().lock().unwrap().snapshot().unwrap();
    let workspace_id = tenant.workspace_id();
    let root_worktree_id: WorktreeId =
        serde_json::from_value(snapshot["root_worktree_id"].clone()).unwrap();
    let bound = ConnectionWorkspace {
        tenant: tenant.clone(),
        workspaces: Arc::clone(&tenants) as Workspaces,
    };

    // Build an Agent runtime with a stubbed Claude adapter + FixtureAgentPty so
    // launching a live Agent needs no external CLI process.
    let mut adapters = AdapterRegistry::new();
    let adapter = ClaudeAdapter::new(StubClaudeProvisioner(root.clone()));
    let profile = adapter.profile().clone();
    adapters.register(profile, Box::new(adapter)).unwrap();
    let agent: SharedAgentRuntime = Arc::new(SharedAgentState {
        owner: Mutex::new(AgentRuntime::with_dispatch(
            generation,
            adapters,
            FixtureAgentStore,
            FixtureAgentJournal,
            FixtureAgentPty,
            AgentProfileId::new("claude").unwrap(),
            Geometry { cols: 80, rows: 24 },
            DispatchStore::new(data.join("dispatch")),
        )),
        readiness: Arc::new(SystemAgentReadiness::default()),
        launch_environment: None,
    });

    // Build a real generic terminal runtime with DaemonPty.
    let children = Arc::new(SpawnedChildren::default());
    let shutdown = Arc::new(ShutdownRequest::new());
    let (pty, observations) = DaemonPty::new(
        Arc::new(TerminalPipelineMetrics::default()),
        Arc::clone(&children),
        Arc::clone(&shutdown),
    );
    let user_env = Arc::new(UserEnvironment::new(data.clone(), OpCli));
    let terminal = new_terminal_runtime(
        &data,
        generation,
        root.clone(),
        pty,
        Arc::clone(&tenants) as Workspaces,
        Arc::clone(&user_env),
        usagi_daemon::usecase::terminal_retention_ipc::SharedTerminalRetention::new(),
        &children,
        false,
        GENERIC_TERMINAL_LIMIT,
    )
    .unwrap();
    let _prepared_env = user_env.prepare(&root).unwrap();

    // Launch one live Agent and one live generic terminal in the workspace root.
    let scope_resolver = FixedScopeResolver {
        workspace: workspace_id,
        worktree_id: root_worktree_id,
        working_directory: root.clone(),
    };
    let agent_admission = agent
        .lock()
        .unwrap()
        .launch(
            &OperationId::new().to_string(),
            &AgentLaunchIntent {
                workspace: workspace_id,
                session: None,
                profile: Some(AgentProfileId::new("claude").unwrap()),
                model: None,
            },
            &scope_resolver,
        )
        .unwrap();
    agent
        .lock()
        .unwrap()
        .output(&agent_admission.terminal, b"AGENT-SCREEN-LINE\r\n".to_vec())
        .unwrap();

    let conn = ConnectionId::new();
    let client = ClientId::new();
    let launch_reply = TerminalOwner::handle(
        &mut *terminal.lock().unwrap(),
        TerminalRequestContext {
            connection: conn,
            client,
            request: RequestId::new(),
        },
        TerminalRequest::Launch {
            intent: TerminalLaunchIntent {
                request: TerminalLaunchRequest {
                    profile_id: TerminalProfileId::new("login-shell").unwrap(),
                    scope: TerminalLaunchScope {
                        workspace_id,
                        session_id: None,
                        worktree_id: root_worktree_id,
                    },
                },
                geometry: TerminalGeometry { cols: 80, rows: 24 },
                launch_operation: Some(OperationId::new()),
            },
        },
    )
    .unwrap();
    let TerminalResponse::Launch {
        terminal: generic_terminal,
        ..
    } = launch_reply
    else {
        panic!("expected Launch");
    };
    let _ = terminal
        .lock()
        .unwrap()
        .output(&generic_terminal, b"GENERIC-SCREEN-LINE\r\n".to_vec())
        .unwrap();

    // Exercise persist_due, flush_all, gc_from_owners, and start_screen_checkpoint_worker.
    let checkpoints = Arc::new(screen_checkpoint::SharedScreenCheckpointRuntime::open(
        &data,
    ));
    assert_eq!(checkpoints.persist_due(&agent, &terminal), 2);
    // Throttled immediately after persist_due.
    assert_eq!(checkpoints.persist_due(&agent, &terminal), 0);
    // flush_all forces capture & commit on both live runtimes.
    assert_eq!(checkpoints.flush_all(&agent, &terminal), 2);
    // Verify committed checkpoint pointer on Agent runtime is readable.
    let agent_cp_ref = agent
        .lock()
        .unwrap()
        .screen_checkpoint_for(&agent_admission.terminal)
        .unwrap();
    assert!(
        checkpoints
            .load_verified(agent_admission.terminal.terminal_id, &agent_cp_ref)
            .is_ok()
    );
    // Unreferenced checkpoint object (plus any superseded earlier checkpoint
    // from persist_due before flush_all) gets GC'd only when this generation is
    // the sole active owner (never while draining, on corrupt registry, or
    // while another non-retired generation is registered).
    let orphan_id = TerminalId::new();
    let mut screen = usagi_core::usecase::vt_screen::VtScreen::new(4, 24);
    screen.advance(b"orphan");
    let orphan_ref = checkpoints
        .persist_one(orphan_id, 1, &screen.checkpoint())
        .unwrap();
    let registry_file = GenerationRegistryFile::new(&data).unwrap();
    let registry = GenerationRegistry::new(registry_file, DEFAULT_GENERATION_LIMIT);
    let draining_gate = AdmissionGate::new(
        generation,
        usagi_daemon::usecase::generation::GenerationRole::Draining,
    );
    assert_eq!(
        checkpoints.gc_from_owners(&agent, &terminal, &draining_gate, &registry),
        0
    );
    let active_gate = AdmissionGate::new(
        generation,
        usagi_daemon::usecase::generation::GenerationRole::Active,
    );
    // Corrupt registry fails closed without deleting checkpoints.
    let generations_path = data.join("daemon/generations.json");
    std::fs::write(&generations_path, "not-json").unwrap();
    assert_eq!(
        checkpoints.gc_from_owners(&agent, &terminal, &active_gate, &registry),
        0
    );
    std::fs::remove_file(&generations_path).unwrap();
    // A second draining generation blocks GC until it retires.
    let peer_gen = usagi_core::domain::id::DaemonGeneration::new();
    let process = usagi_daemon::usecase::generation::ProcessIdentity {
        pid: std::process::id(),
        start_identity: "test-proc".to_owned(),
        process_group: std::process::id(),
    };
    let peer_doc = usagi_daemon::usecase::authority::registry::RegistryDocument {
        schema: usagi_daemon::usecase::authority::registry::REGISTRY_SCHEMA.to_owned(),
        revision: 1,
        current: Some(generation),
        generations: vec![
            usagi_daemon::usecase::authority::registry::GenerationEntry {
                generation,
                role: usagi_daemon::usecase::generation::GenerationRole::Active,
                endpoint: data.join("daemon/g1.sock").display().to_string(),
                process: process.clone(),
                expected_build: current_build(),
                verified_build: Some(current_build()),
                revision: 1,
            },
            usagi_daemon::usecase::authority::registry::GenerationEntry {
                generation: peer_gen,
                role: usagi_daemon::usecase::generation::GenerationRole::Draining,
                endpoint: data.join("daemon/g2.sock").display().to_string(),
                process,
                expected_build: current_build(),
                verified_build: Some(current_build()),
                revision: 1,
            },
        ],
        handoff: None,
        completed_operation: None,
    };
    let initial_snap = registry.load().unwrap();
    let peer_snap = registry.commit(&initial_snap, peer_doc.clone()).unwrap();
    assert_eq!(
        checkpoints.gc_from_owners(&agent, &terminal, &active_gate, &registry),
        0
    );
    assert!(checkpoints.load_verified(orphan_id, &orphan_ref).is_ok());
    // Once the peer is Retired, sole-active GC reclaims unreferenced objects.
    let mut retired_doc = peer_doc;
    retired_doc.revision = 2;
    retired_doc.generations[1].role = usagi_daemon::usecase::generation::GenerationRole::Retired;
    let _ = registry.commit(&peer_snap, retired_doc).unwrap();
    assert!(checkpoints.gc_from_owners(&agent, &terminal, &active_gate, &registry) >= 1);
    assert_eq!(
        checkpoints.load_verified(orphan_id, &orphan_ref),
        Err(usagi_daemon::usecase::screen_checkpoint::ScreenCheckpointError::Missing)
    );
    assert!(
        checkpoints
            .load_verified(agent_admission.terminal.terminal_id, &agent_cp_ref)
            .is_ok()
    );

    // Start the real checkpoint worker with a fresh throttle and new Agent
    // output, wait deterministically until its first persist_due tick commits
    // the new revision, then shut it down cleanly (exercising both closures).
    agent
        .lock()
        .unwrap()
        .output(&agent_admission.terminal, b"WORKER-TICK-LINE\r\n".to_vec())
        .unwrap();
    let expected_revision = agent
        .lock()
        .unwrap()
        .live_screen_revisions()
        .into_iter()
        .find(|(t, _)| *t == agent_admission.terminal)
        .unwrap()
        .1;
    let worker_checkpoints = Arc::new(screen_checkpoint::SharedScreenCheckpointRuntime::open(
        &data,
    ));
    let worker_shutdown = Arc::new(ShutdownRequest::new());
    let worker = screen_checkpoint::start_screen_checkpoint_worker(
        Arc::clone(&worker_checkpoints),
        Arc::clone(&agent),
        Arc::clone(&terminal),
        Arc::clone(&worker_shutdown),
    )
    .unwrap();
    let tick_deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let committed_rev = agent
            .lock()
            .unwrap()
            .screen_checkpoint_for(&agent_admission.terminal)
            .map(|r| r.revision);
        if committed_rev == Some(expected_revision) {
            break;
        }
        assert!(
            Instant::now() < tick_deadline,
            "screen checkpoint worker did not commit first tick"
        );
        std::thread::yield_now();
    }
    worker_shutdown.request();
    worker.join().unwrap();

    // Exercise restore_plan::dispatch for PermissionDenied, OwnershipUnknown, and Ok.
    let hello = ServerHello {
        connection_nonce: "nonce".to_owned(),
        connection_id: usagi_core::infrastructure::ipc::ConnectionId(conn.to_string()),
        daemon_generation: usagi_core::infrastructure::ipc::DaemonGeneration(
            generation.to_string(),
        ),
        generation_role: GenerationRole::Active,
        protocol: ProtocolVersion {
            generation: 1,
            revision: 0,
        },
        capabilities: usagi_core::infrastructure::ipc::server_advertised_capabilities(
            GenerationRole::Active,
        ),
        build: current_build(),
        limits: ProtocolLimits::default(),
        daemon_process: None,
    };
    let denied = restore_plan::dispatch(
        &agent,
        &terminal,
        &bound,
        workspace_id,
        usagi_core::infrastructure::ipc::RequestId("r-denied".to_owned()),
        &serde_json::json!({ "kind": "restore_plan", "caller_context": {} }),
        &hello,
    );
    assert!(matches!(
        denied.kind,
        EnvelopeKind::Response {
            outcome: ResponseOutcome::Error(ref err),
            ..
        } if err.code == ErrorCode::PermissionDenied
    ));
    let unknown = restore_plan::dispatch(
        &agent,
        &terminal,
        &bound,
        WorkspaceId::new(),
        usagi_core::infrastructure::ipc::RequestId("r-unknown".to_owned()),
        &serde_json::json!({ "kind": "restore_plan" }),
        &hello,
    );
    assert!(matches!(
        unknown.kind,
        EnvelopeKind::Response {
            outcome: ResponseOutcome::Error(ref err),
            ..
        } if err.code == ErrorCode::OwnershipUnknown
    ));
    let ok = restore_plan::dispatch(
        &agent,
        &terminal,
        &bound,
        workspace_id,
        usagi_core::infrastructure::ipc::RequestId("r-ok".to_owned()),
        &serde_json::json!({ "kind": "restore_plan" }),
        &hello,
    );
    assert!(matches!(
        ok.kind,
        EnvelopeKind::Response {
            outcome: ResponseOutcome::Ok,
            ..
        }
    ));

    // Attach and cleanly exit the spawned shell so no background PTY reader thread lingers.
    let attached = TerminalOwner::handle(
        &mut *terminal.lock().unwrap(),
        TerminalRequestContext {
            connection: conn,
            client,
            request: RequestId::new(),
        },
        TerminalRequest::Attach {
            terminal: generic_terminal.clone(),
            geometry: None,
        },
    )
    .unwrap();
    let TerminalResponse::Attached(attached) = attached else {
        panic!("expected Attached");
    };
    TerminalOwner::handle(
        &mut *terminal.lock().unwrap(),
        TerminalRequestContext {
            connection: conn,
            client,
            request: RequestId::new(),
        },
        TerminalRequest::Input {
            terminal: generic_terminal.clone(),
            subscription: attached.subscription,
            input_seq: 0,
            input_operation: Some(OperationId::new()),
            bytes: b"exit\n".to_vec(),
        },
    )
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match observations.recv_timeout(remaining).unwrap() {
            PtyObservation::Output(_, _) => {}
            PtyObservation::Exited(exited, _, _) if exited == generic_terminal => break,
            PtyObservation::Exited(_, _, _) | PtyObservation::Shutdown => break,
        }
    }
}

#[test]
fn resolve_effective_role_from_catalog_logs_actionable_diagnostics_on_malformed_or_invalid_roles() {
    use usagi_core::domain::role::{RoleId, RoleScope};

    let root = tempfile::tempdir().unwrap();
    let data_home = root.path().join("data");
    let workspace = root.path().join("workspace");
    std::fs::create_dir_all(&data_home).unwrap();
    std::fs::create_dir_all(workspace.join(".usagi")).unwrap();

    // Valid custom catalog resolves explicit session role and root default.
    std::fs::write(
        workspace.join(".usagi/roles.toml"),
        concat!(
            "version = 1\n",
            "[defaults]\nroot = \"lead\"\nsession = \"worker\"\n",
            "[roles.lead]\nsummary = \"Lead\"\nscopes = [\"root\"]\ninstructions = \"lead-inst\"\n",
            "[roles.worker]\nsummary = \"Worker\"\nscopes = [\"session\"]\ninstructions = \"worker-inst\"\n",
        ),
    )
    .unwrap();
    let worker_id = RoleId::new("worker").unwrap();
    let lead_id = RoleId::new("lead").unwrap();
    assert_eq!(
        agent_provisioning::resolve_effective_role_from_catalog(
            &data_home,
            &workspace,
            Some(&worker_id),
            RoleScope::Session,
        ),
        Ok(Some((
            worker_id.clone(),
            "worker-inst".to_owned(),
            usagi_core::domain::role::RoleEffort::default()
        )))
    );
    assert_eq!(
        agent_provisioning::resolve_effective_role_from_catalog(
            &data_home,
            &workspace,
            None,
            RoleScope::Root,
        ),
        Ok(Some((
            lead_id.clone(),
            "lead-inst".to_owned(),
            usagi_core::domain::role::RoleEffort::default()
        )))
    );
    // Legacy session with no assigned role stays generic even when a catalog exists.
    assert_eq!(
        agent_provisioning::resolve_effective_role_from_catalog(
            &data_home,
            &workspace,
            None,
            RoleScope::Session,
        ),
        Ok(None)
    );

    // Scope mismatch and unknown role fail resolution and log diagnostics under `data_home/logs`.
    let missing_id = RoleId::new("missing").unwrap();
    for bad in [&lead_id, &missing_id] {
        assert_eq!(
            agent_provisioning::resolve_effective_role_from_catalog(
                &data_home,
                &workspace,
                Some(bad),
                RoleScope::Session,
            ),
            Err(())
        );
    }
    let log_contents = std::fs::read_dir(data_home.join("logs"))
        .unwrap()
        .filter_map(Result::ok)
        .map(|entry| std::fs::read_to_string(entry.path()).unwrap())
        .collect::<String>();
    assert!(
        log_contents.contains("agent role resolution failed for scope Session: role \"lead\""),
        "{log_contents}"
    );
    assert!(
        log_contents
            .contains("agent role resolution failed for scope Session: unknown role \"missing\""),
        "{log_contents}"
    );
}

#[test]
fn resolve_effective_role_from_catalog_logs_safe_diagnostics_without_leaking_instructions() {
    use usagi_core::domain::role::{RoleId, RoleScope};

    let root = tempfile::tempdir().unwrap();
    let data_home = root.path().join("data");
    let workspace = root.path().join("workspace");
    std::fs::create_dir_all(&data_home).unwrap();
    std::fs::create_dir_all(workspace.join(".usagi")).unwrap();
    let worker_id = RoleId::new("worker").unwrap();
    let sentinel = "ROLE_SECRET_DO_NOT_LOG";

    for bad_toml in [
        format!(
            "version = 1\n[roles.worker]\nsummary = \"W\"\nscopes = [\"session\"]\ninstructions = \"{sentinel}\\q\"\n"
        ),
        format!(
            "version = 1\n[roles.worker]\nsummary = \"W\"\nscopes = [\"session\"]\ninstructions = \"{sentinel}\"\nextra = \"{sentinel}\"\n"
        ),
        "version = 99\n".to_owned(),
    ] {
        std::fs::write(workspace.join(".usagi/roles.toml"), bad_toml).unwrap();
        assert_eq!(
            agent_provisioning::resolve_effective_role_from_catalog(
                &data_home,
                &workspace,
                Some(&worker_id),
                RoleScope::Session,
            ),
            Err(())
        );
    }

    let log_contents = std::fs::read_dir(data_home.join("logs"))
        .unwrap()
        .filter_map(Result::ok)
        .map(|entry| std::fs::read_to_string(entry.path()).unwrap())
        .collect::<String>();
    assert!(
        log_contents.contains(
            "agent role catalog unavailable during pre-spawn setup: malformed role catalog"
        ),
        "{log_contents}"
    );
    assert!(
        log_contents.contains(
            "agent role catalog unavailable during pre-spawn setup: unsupported role catalog version 99"
        ),
        "{log_contents}"
    );
    assert!(!log_contents.contains(sentinel), "{log_contents}");
}

#[test]
fn effective_role_instruction_handles_session_scope_unknown_workspace_unknown_session_and_poisoned_lock()
 {
    let temporary = tempfile::tempdir().unwrap();
    let workspace = temporary.path().join("workspace");
    let data = temporary.path().join("data");
    std::fs::create_dir_all(workspace.join(".usagi")).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    let data_home = paths::DataHome::new(&data, paths::RuntimeMode::Production);
    let sessions = open_session_runtime(
        workspace.clone(),
        &data.join("daemon"),
        &data,
        DaemonGeneration::new(),
    )
    .unwrap();
    let workspace_id = WorkspaceId::new();
    let workspaces = one_workspace(&data.join("daemon"), &workspace, sessions, workspace_id);

    // Unknown workspace returns Err(()).
    let mut unknown_ws_ctx = provision_context(Some(SessionId::new()));
    unknown_ws_ctx.scope.workspace_id = WorkspaceId::new();
    assert_eq!(
        effective_role_instruction(&workspaces, &data_home, &workspace, &unknown_ws_ctx),
        Err(())
    );

    // Known workspace, unknown session returns Err(()).
    let mut unknown_session_ctx = provision_context(Some(SessionId::new()));
    unknown_session_ctx.scope.workspace_id = workspace_id;
    assert_eq!(
        effective_role_instruction(&workspaces, &data_home, &workspace, &unknown_session_ctx),
        Err(())
    );

    // Valid session resolves session-scoped default role from catalog.
    let mut managed = usagi_core::domain::session_lifecycle::ManagedSession::new_creating_with_role(
        "worker-1".into(),
        usagi_core::domain::id::OperationId::new(),
        chrono::Utc::now(),
        Some(usagi_core::domain::role::RoleId::new("worker").unwrap()),
    );
    managed.lifecycle = usagi_core::domain::session_lifecycle::SessionLifecycle::Available;
    let known_session = managed.session_id;
    let lifecycle_store = usagi_core::infrastructure::store::lifecycle::DaemonLifecycleStore::new(
        &data.join("daemon"),
    );
    let state = lifecycle_store.load().unwrap().unwrap();
    let mut updated = state.clone();
    updated.sessions.push(managed);
    lifecycle_store
        .replace_if_revision(state.state_revision, &updated)
        .unwrap();
    std::fs::write(
        workspace.join(".usagi/roles.toml"),
        "version = 1\n[defaults]\nsession = \"worker\"\n[roles.worker]\nsummary = \"W\"\nscopes = [\"session\"]\ninstructions = \"do work\"\n",
    )
    .unwrap();
    let mut valid_session_ctx = provision_context(Some(known_session));
    valid_session_ctx.scope.workspace_id = workspace_id;
    let resolved =
        effective_role_instruction(&workspaces, &data_home, &workspace, &valid_session_ctx)
            .unwrap()
            .unwrap();
    assert_eq!(resolved.0.as_str(), "worker");
    assert_eq!(resolved.1, "do work");

    // Poisoned session runtime mutex fails closed with Err(()).
    let bound = workspaces.workspace(workspace_id).unwrap();
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _guard = bound.runtime().lock().unwrap();
        panic!("poison session mutex");
    }));
    assert_eq!(
        effective_role_instruction(&workspaces, &data_home, &workspace, &valid_session_ctx),
        Err(())
    );
}

struct SandboxPolicyFixture {
    _temp: tempfile::TempDir,
    root: PathBuf,
    workspace: PathBuf,
    home: PathBuf,
    cache: PathBuf,
    tmpdir: PathBuf,
    launch_root: PathBuf,
    ro_root: PathBuf,
    backend: PathBuf,
}

impl SandboxPolicyFixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let workspace = root.join("workspace");
        let home = root.join("home");
        let cache = root.join("cache");
        let tmpdir = root.join("tmp");
        let launch_root = root.join("launch");
        let ro_root = root.join("readonly");
        let backend = root.join("bwrap");
        for dir in [&workspace, &home, &cache, &tmpdir, &launch_root, &ro_root] {
            std::fs::create_dir_all(dir).unwrap();
        }
        std::fs::create_dir_all(workspace.join(".git")).unwrap();
        std::fs::write(&backend, "#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&backend, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        Self {
            _temp: temp,
            root,
            workspace,
            home,
            cache,
            tmpdir,
            launch_root,
            ro_root,
            backend,
        }
    }

    fn base(&self) -> SandboxPolicyInputs<'_> {
        SandboxPolicyInputs {
            mode: SandboxMode::Session,
            agent: DefaultModel::Claude,
            workspace_root: &self.workspace,
            launch_roots: std::slice::from_ref(&self.launch_root),
            tmpdir: Some(&self.tmpdir),
            home: Some(&self.home),
            cache_dir: Some(&self.cache),
            backend: Some(&self.backend),
            passthrough: false,
            read_only_roots: std::slice::from_ref(&self.ro_root),
        }
    }
}

#[test]
fn validate_claude_sandbox_policy_for_platform_covers_platform_passthrough_and_macos_keychains() {
    let fx = SandboxPolicyFixture::new();
    let base = fx.base();

    assert_eq!(
        agent_provisioning::validate_claude_sandbox_policy_for_platform(
            &base,
            claude_sandbox::Platform::Unsupported,
        ),
        Err(ClaudeSandboxPolicyError::MissingBackend)
    );
    assert_eq!(
        agent_provisioning::validate_claude_sandbox_policy_for_platform(
            &SandboxPolicyInputs {
                passthrough: true,
                backend: None,
                ..base
            },
            claude_sandbox::Platform::Linux,
        ),
        Ok(())
    );
    assert_eq!(
        agent_provisioning::validate_claude_sandbox_policy_for_platform(
            &SandboxPolicyInputs {
                backend: None,
                ..base
            },
            claude_sandbox::Platform::Linux,
        ),
        Err(ClaudeSandboxPolicyError::MissingBackend)
    );
    assert_eq!(
        agent_provisioning::validate_claude_sandbox_policy_for_platform(
            &base,
            claude_sandbox::Platform::Linux,
        ),
        Ok(())
    );
    assert_eq!(
        agent_provisioning::validate_claude_sandbox_policy_for_platform(
            &base,
            claude_sandbox::Platform::MacOs,
        ),
        Ok(())
    );

    let keychain_ws = fx.home.join("Library/Keychains/repo");
    std::fs::create_dir_all(keychain_ws.join(".git")).unwrap();
    assert_eq!(
        agent_provisioning::validate_claude_sandbox_policy_for_platform(
            &SandboxPolicyInputs {
                workspace_root: &keychain_ws,
                ..base
            },
            claude_sandbox::Platform::MacOs,
        ),
        Err(ClaudeSandboxPolicyError::ProtectedWorkspaceAncestor)
    );
    let library_ws = fx.home.join("Library");
    std::fs::create_dir_all(library_ws.join(".git")).unwrap();
    assert_eq!(
        agent_provisioning::validate_claude_sandbox_policy_for_platform(
            &SandboxPolicyInputs {
                mode: SandboxMode::Root,
                workspace_root: &library_ws,
                launch_roots: &[],
                tmpdir: None,
                cache_dir: None,
                read_only_roots: &[],
                ..base
            },
            claude_sandbox::Platform::MacOs,
        ),
        Err(ClaudeSandboxPolicyError::ProtectedWorkspaceAncestor)
    );
    // Session mode bypasses Root git-common-dir checks and hits the state_directory
    // overlap guard directly, while allowing a parent workspace equal to `$HOME`
    // (where `protected_in_family` is true via prefix containment, not starts_with).
    let claude_state_ws = fx.home.join(".claude/repo");
    std::fs::create_dir_all(&claude_state_ws).unwrap();
    assert_eq!(
        agent_provisioning::validate_claude_sandbox_policy_for_platform(
            &SandboxPolicyInputs {
                workspace_root: &claude_state_ws,
                ..base
            },
            claude_sandbox::Platform::Linux,
        ),
        Err(ClaudeSandboxPolicyError::ProtectedWorkspaceAncestor)
    );
    assert_eq!(
        agent_provisioning::validate_claude_sandbox_policy_for_platform(
            &SandboxPolicyInputs {
                workspace_root: &fx.home,
                ..base
            },
            claude_sandbox::Platform::Linux,
        ),
        Ok(())
    );
}

#[test]
fn validate_claude_sandbox_policy_for_platform_rejects_missing_non_canonical_and_non_git_roots() {
    let fx = SandboxPolicyFixture::new();
    let base = fx.base();

    let missing_ws = fx.root.join("missing-ws");
    assert_eq!(
        agent_provisioning::validate_claude_sandbox_policy_for_platform(
            &SandboxPolicyInputs {
                workspace_root: &missing_ws,
                ..base
            },
            claude_sandbox::Platform::Linux,
        ),
        Err(ClaudeSandboxPolicyError::InvalidWritableRoot)
    );
    assert_eq!(
        agent_provisioning::validate_claude_sandbox_policy_for_platform(
            &SandboxPolicyInputs {
                read_only_roots: &[fx.root.join("missing-ro")],
                ..base
            },
            claude_sandbox::Platform::Linux,
        ),
        Err(ClaudeSandboxPolicyError::InvalidWritableRoot)
    );
    let non_canonical_launch = fx.root.join("launch/../launch");
    assert_eq!(
        secure_path::validate_owned_path(&non_canonical_launch, true),
        Ok(())
    );
    assert_eq!(
        agent_provisioning::validate_claude_sandbox_policy_for_platform(
            &SandboxPolicyInputs {
                launch_roots: &[non_canonical_launch],
                ..base
            },
            claude_sandbox::Platform::Linux,
        ),
        Err(ClaudeSandboxPolicyError::InvalidWritableRoot)
    );
    let non_canonical_ro = fx.root.join("readonly/../readonly");
    assert_eq!(
        secure_path::validate_owned_path(&non_canonical_ro, true),
        Ok(())
    );
    assert_eq!(
        agent_provisioning::validate_claude_sandbox_policy_for_platform(
            &SandboxPolicyInputs {
                read_only_roots: &[non_canonical_ro],
                ..base
            },
            claude_sandbox::Platform::Linux,
        ),
        Err(ClaudeSandboxPolicyError::InvalidWritableRoot)
    );
    let bad_git_ws = fx.root.join("bad-git-ws");
    std::fs::create_dir_all(&bad_git_ws).unwrap();
    std::fs::write(bad_git_ws.join(".git"), "not-a-gitdir-header\n").unwrap();
    assert_eq!(
        agent_provisioning::validate_claude_sandbox_policy_for_platform(
            &SandboxPolicyInputs {
                mode: SandboxMode::Root,
                workspace_root: &bad_git_ws,
                launch_roots: &[],
                tmpdir: None,
                home: None,
                cache_dir: None,
                read_only_roots: &[],
                ..base
            },
            claude_sandbox::Platform::Linux,
        ),
        Err(ClaudeSandboxPolicyError::ProtectedWorkspaceAncestor)
    );
}

#[test]
fn a_later_home_tenant_reuses_only_the_exact_held_singleton() {
    let home = tempfile::tempdir_in("/tmp").unwrap();
    let path = paths::workspace_fence_path(home.path());
    std::fs::create_dir_all(path.parent().unwrap().parent().unwrap()).unwrap();
    let held = Arc::new(OnceLock::new());
    let fences = FileWorkspaceFences {
        pid: std::process::id(),
        singleton: Some((path.clone(), Arc::clone(&held))),
    };
    let lock = FileInstanceLock {
        path: path.clone(),
        held: RefCell::new(None),
    };
    assert!(lock.acquire().unwrap());
    let tenant = fences.fence_for(home.path());
    assert_eq!(
        tenant.acquire().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    held.set(lock.locked_inode().unwrap()).unwrap();
    assert_eq!(tenant.acquire().unwrap(), WorkspaceFenceOutcome::Acquired);
    drop(tenant);
    let other = FileInstanceLock {
        path: path.clone(),
        held: RefCell::new(None),
    };
    assert!(!other.acquire().unwrap());
    std::fs::rename(&path, path.with_extension("old")).unwrap();
    assert!(other.acquire().unwrap());
    assert!(fences.fence_for(home.path()).acquire().is_err());
}
