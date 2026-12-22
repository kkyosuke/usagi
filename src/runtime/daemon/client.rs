//! Client-side daemon connection, deadline transport, owner routing, doctor repair, and replacement.

use super::{
    AppInfo, BuildIdentity, BuildObservation, BuildRolloverTrigger, CliDaemonCommand, ClientError,
    ClientPolicy, ClientWorkspace, DaemonClient, DaemonRecordStore, DeadlineConnection,
    DeadlineStream, Duration, EndpointObservation, ExactProcessControl, FileInstanceLock,
    FsRecordFile, InstanceLock, Instant, IpcClient, LivenessProbe, LockedPrivateFile,
    MonotonicClock, Mutex, OnceLock, Path, PathBuf, PolicyClient, PresentationDaemonCommand,
    PrivateLockModePolicy, PrivateLockWait, ProcessObservation, Read, RealSleeper, RefCell,
    Sleeper, TerminalLaneBudget, TransitionMode, Write, acquire_bootstrap_lock,
    acquire_lifecycle_lock_io_within, bootstrap, bootstrap_client, ensure_private_dir,
    live_generation_endpoints, lock_private_exclusive, manual_operation_id,
    map_bootstrap_lock_error, observe_generation_process, opened_workspace, paths, peer_pid,
    read_generation_client_auth_token, read_locator, read_pending_daemon_agent_restart,
    read_registry_document, request_replacement_while_locked, retire_stale_current_preserving, run,
    run_with_lifecycle_custody,
};

/// The workspace a client process declares in its handshake.
///
/// An opened workspace wins: that is the workspace whose sessions, scopes, and
/// PR inventory the surface is about to display, and the daemon must serve
/// exactly it. Otherwise the daemon-injected trusted root wins, so a provisioned
/// MCP child declares the daemon's own workspace instead of whatever directory
/// the provider left it in. Every remaining surface declares its canonical
/// working directory: the daemon admits that directory when it is the trusted
/// root or below it, which covers subdirectories and session worktrees without
/// running Git per client start. A directory that cannot be canonicalized is
/// declared as spelled, so the daemon refuses it rather than this client
/// guessing that it matches.
pub(super) fn declared_client_workspace(
    opened: Option<PathBuf>,
    injected: Option<std::ffi::OsString>,
    cwd: std::io::Result<PathBuf>,
) -> ClientWorkspace {
    if let Some(opened) = opened {
        return ClientWorkspace::Selected {
            root: paths::wire_workspace_root(opened),
        };
    }
    let candidate = injected
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| cwd.ok());
    let root = candidate.map_or_else(String::new, |path| {
        paths::wire_workspace_root(paths::canonical_workspace_root(&path).unwrap_or(path))
    });
    ClientWorkspace::Bound { root }
}

#[coverage(off)] // coverage: reason=composition owner=daemon expires=2027-01-31 tests=the_declared_workspace_prefers_the_opened_one_then_the_injected_root
pub(super) fn client_workspace() -> ClientWorkspace {
    declared_client_workspace(
        opened_workspace(),
        std::env::var_os(paths::WORKSPACE_ROOT_ENV),
        std::env::current_dir(),
    )
}

/// Connect to the daemon for this binary's isolated runtime channel. Every
/// channel reuses an exact artifact. A different known artifact is reused when
/// its protocol handshake is compatible. Development may first request one
/// planned replacement; installed/local clients never churn a live daemon as a
/// side effect of connecting.
///
/// The returned lane is deadline-armed by construction: there is no way to
/// obtain an unbounded daemon socket from this module. `connect_budget_ms`
/// bounds bootstrap, connect and handshake; each later request re-arms the lane
/// with its own budget through [`rearm_lane`].
#[coverage(off)] // coverage: reason=composition owner=daemon expires=2027-01-31 tests=cli_daemon_request_autostarts_without_manual_daemon_start
pub(crate) fn client(
    policy: ClientPolicy,
    connect_budget_ms: u64,
) -> Result<LaneClient, ClientError> {
    client_for(policy, &client_workspace(), connect_budget_ms)
}

#[coverage(off)] // coverage: reason=composition owner=daemon expires=2027-01-31 tests=cli_daemon_request_autostarts_without_manual_daemon_start
pub(super) fn client_for(
    policy: ClientPolicy,
    workspace: &ClientWorkspace,
    connect_budget_ms: u64,
) -> Result<LaneClient, ClientError> {
    let clock = SystemClock::new();
    bootstrap_client(workspace, |data_dir, build| {
        connect_client(
            data_dir,
            policy,
            build.clone(),
            workspace.clone(),
            |stream| deadline_transport(clock, stream, connect_budget_ms),
        )
    })
}

/// Wraps an established socket in this process's deadline transport.
pub(crate) fn deadline_transport(
    clock: SystemClock,
    stream: std::os::unix::net::UnixStream,
    budget_ms: u64,
) -> LaneStream {
    DeadlineStream::new(clock, DeadlineUnixStream(stream), budget_ms)
}

/// Restarts a lane's end-to-end budget for the request that is about to be
/// sent. A lane keeps one connection across requests (its attachments and input
/// ledger live there), so the budget is per request rather than per connection.
pub(crate) fn rearm_lane(client: &mut LaneClient, budget_ms: u64) {
    usagi_core::infrastructure::client::DaemonSession::rearm(client, budget_ms);
}

/// Borrows a lane's underlying socket, for composition-owned passive
/// observation (the restore watcher clones it to peek for EOF).
pub(crate) fn lane_socket(client: &LaneClient) -> &std::os::unix::net::UnixStream {
    &client.transport().get_ref().0
}

/// Development's one-attempt-per-daemon-artifact guard
/// ([`bootstrap::OncePerArtifact`]).
pub(super) static ATTEMPTED_REPLACEMENTS: bootstrap::OncePerArtifact =
    bootstrap::OncePerArtifact::new();

/// The daemon artifacts whose reuse this process has already recorded, so a
/// standing mismatch costs one log line instead of one per bootstrapped lane.
pub(super) static LOGGED_MISMATCHES: bootstrap::OncePerArtifact = bootstrap::OncePerArtifact::new();

pub(super) const fn should_attempt_automatic_replacement(mode: paths::RuntimeMode) -> bool {
    matches!(mode, paths::RuntimeMode::Development)
}

/// The log entry for a compatible client that keeps talking to a daemon built
/// from another artifact, or `None` when this process already recorded that same
/// standing mismatch.
///
/// Reusing the daemon preserves live Agent conversations, but a stale client is
/// exactly what to look for when a freshly built binary behaves like an older
/// one, so the deliberate mismatch leaves a trail instead of being silent. Every
/// bootstrapped lane observes the same mismatch, hence one entry per daemon
/// artifact rather than one per connection. Only the artifact identities and the
/// non-sensitive reason are recorded.
#[coverage(off)] // coverage: reason=composition owner=daemon expires=2027-01-31 tests=a_reused_development_mismatch_is_recorded_once_per_daemon_artifact
pub(super) fn reused_build_mismatch_record(
    trigger: &BuildRolloverTrigger,
    reason: &str,
) -> Option<String> {
    LOGGED_MISMATCHES
        .claim(&trigger.running_artifact)
        .then(|| {
            format!(
                "client reused the compatible daemon build {} instead of replacing it with {}: {reason}",
                trigger.running_artifact, trigger.expected_artifact
            )
        })
}

/// The real process monotonic clock. Only differences between observations are
/// meaningful; the origin is captured once so a wall-clock jump cannot rewind a
/// deadline.
#[derive(Clone, Copy)]
pub(crate) struct SystemClock {
    origin: Instant,
}

impl SystemClock {
    #[coverage(off)] // coverage: reason=real_io owner=daemon expires=2027-01-31 tests=mcp_e2e
    pub(crate) fn new() -> Self {
        Self {
            origin: Instant::now(),
        }
    }
}

impl MonotonicClock for SystemClock {
    #[coverage(off)] // coverage: reason=real_io owner=daemon expires=2027-01-31 tests=mcp_e2e
    fn now_ms(&self) -> u64 {
        u64::try_from(self.origin.elapsed().as_millis()).unwrap_or(u64::MAX)
    }
}

/// A deadline-armed Unix domain socket. Arming maps to OS receive/send timeouts
/// so a stalled daemon cannot block a surface past its policy budget.
pub(crate) struct DeadlineUnixStream(pub(super) std::os::unix::net::UnixStream);

#[coverage(off)] // coverage: reason=real_io owner=daemon expires=2027-01-31 tests=a_hung_daemon_bounds_one_keystroke_and_resolves_it_by_ledger_query
impl Read for DeadlineUnixStream {
    #[coverage(off)] // coverage: reason=real_io owner=daemon expires=2027-01-31 tests=mcp_e2e
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.0.read(buf)
    }
}

#[coverage(off)] // coverage: reason=real_io owner=daemon expires=2027-01-31 tests=a_hung_daemon_bounds_one_keystroke_and_resolves_it_by_ledger_query
impl Write for DeadlineUnixStream {
    #[coverage(off)] // coverage: reason=real_io owner=daemon expires=2027-01-31 tests=mcp_e2e
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.write(buf)
    }
    #[coverage(off)] // coverage: reason=real_io owner=daemon expires=2027-01-31 tests=mcp_e2e
    fn flush(&mut self) -> std::io::Result<()> {
        self.0.flush()
    }
}

#[coverage(off)] // coverage: reason=real_io owner=daemon expires=2027-01-31 tests=a_hung_daemon_bounds_one_keystroke_and_resolves_it_by_ledger_query
impl DeadlineConnection for DeadlineUnixStream {
    #[coverage(off)] // coverage: reason=real_io owner=daemon expires=2027-01-31 tests=mcp_e2e
    fn set_read_deadline(&mut self, timeout: std::time::Duration) -> std::io::Result<()> {
        self.0.set_read_timeout(Some(timeout))
    }
    #[coverage(off)] // coverage: reason=real_io owner=daemon expires=2027-01-31 tests=mcp_e2e
    fn set_write_deadline(&mut self, timeout: std::time::Duration) -> std::io::Result<()> {
        self.0.set_write_timeout(Some(timeout))
    }
}

/// The only daemon byte stream this composition root builds: an OS socket that
/// always carries an armed end-to-end deadline.
pub(crate) type LaneStream = DeadlineStream<SystemClock, DeadlineUnixStream>;
/// A daemon client over [`LaneStream`]. Every surface — per-request, terminal
/// lane, poll pump, inventory pump — is this one type, so an unbounded socket
/// cannot be introduced without changing the type.
pub(crate) type LaneClient = IpcClient<LaneStream>;

/// This process's client incarnation, declared by every connection it opens.
///
/// It is a canonical resource identity rather than a PID: PIDs are reused, and
/// the daemon keys durable per-client state on this value, so a reused PID would
/// let a new process inherit another one's terminal input operations (#519). It
/// is minted once per process and shared by every lane (per-request, terminal
/// stream, poll pump), which is what makes an operation issued before a reconnect
/// still resolvable afterwards.
pub(super) fn client_incarnation() -> &'static str {
    static INCARNATION: OnceLock<String> = OnceLock::new();
    INCARNATION.get_or_init(|| usagi_core::domain::id::ClientId::new().as_str())
}

pub(super) fn daemon_probe_result_is_reachable<T>(result: &Result<T, ClientError>) -> bool {
    matches!(result, Ok(_) | Err(ClientError::Protocol(_)))
}

/// What one hello against the published endpoint proved.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum EndpointAnswer {
    /// The daemon completed the hello and advertised the build it runs.
    Hello(BuildIdentity),
    /// The daemon answered with a framed refusal: reachable, but it named no
    /// build this client may report.
    Refused,
    /// The attempt failed at the transport.
    Silent,
}

impl EndpointAnswer {
    pub(super) fn is_reachable(&self) -> bool {
        !matches!(self, Self::Silent)
    }

    pub(super) fn into_build(self) -> Option<BuildIdentity> {
        match self {
            Self::Hello(build) => Some(build),
            Self::Refused | Self::Silent => None,
        }
    }
}

pub(super) fn endpoint_answer(result: Result<BuildIdentity, ClientError>) -> EndpointAnswer {
    if !daemon_probe_result_is_reachable(&result) {
        return EndpointAnswer::Silent;
    }
    result.map_or(EndpointAnswer::Refused, EndpointAnswer::Hello)
}

/// How many times a lifecycle verb asks the recorded owner before it reports
/// the endpoint as silent.
///
/// The bound is attempts, not wall clock, because each attempt already carries
/// its own budget: `current_daemon_is_reachable` gives one connect-and-hello
/// [`TerminalLaneBudget::CONNECT_MS`]. A wall-clock ceiling would make the
/// attempt count depend on how each attempt *fails* — a vanished socket fails
/// instantly, while a daemon that accepts the connection and then stalls the
/// hello burns the whole per-attempt budget — so one ceiling buys many tries
/// against the first failure and two against the second. Silence is the verdict
/// everything downstream turns into "this daemon is unusable", and it must not
/// be reached by arithmetic nobody can see.
///
/// The wait is therefore bounded by
/// `ATTEMPTS * CONNECT_MS + (ATTEMPTS - 1) * ENDPOINT_PROBE_DELAY` — the pause
/// falls between attempts, never after the last — and is paid only against a
/// recorded owner that is alive and answering nothing.
pub(super) const ENDPOINT_PROBE_ATTEMPTS: u32 = 4;
/// How long the probe pauses between attempts.
pub(super) const ENDPOINT_PROBE_DELAY: Duration = Duration::from_millis(100);

/// Whether this verb makes a claim about a *running* daemon, and therefore has
/// to know whether the recorded owner still answers.
///
/// Only `status` (which reports it) and a **planned** `replace` (whose
/// transition is a request *to* that daemon) do. A forced replacement makes
/// one separate inventory request to choose a startup workspace, but skips
/// the repeated probe because its refusal cannot prevent the forced stop.
/// `serve` above all must not probe: it would reach the endpoint this very
/// process is about to publish.
///
/// A verb that is not asking, and any state other than a live owner, leaves the
/// observation unmade — which is a statement that nothing was proven, not that
/// the endpoint failed.
pub(super) fn endpoint_probe_is_needed(
    command: &PresentationDaemonCommand,
    state: usagi_core::domain::daemon::DaemonState,
) -> bool {
    matches!(
        command,
        PresentationDaemonCommand::Status
            | PresentationDaemonCommand::Replace {
                mode: TransitionMode::Planned,
                ..
            }
    ) && state == usagi_core::domain::daemon::DaemonState::Alive
}

/// Ask up to `attempts` times, and report silence only after all of them.
///
/// The sleep and the probe are injected so the retry contract — answer as soon
/// as one attempt succeeds, never treat a single refusal as proof, and pause
/// between attempts so a momentarily full accept backlog is asked again — is
/// decided here rather than inside the real client.
///
/// The answering attempt's hello also names the daemon's build, which the
/// report carries beside the observation.
pub(super) fn endpoint_observation_within(
    attempts: u32,
    sleep: &dyn Fn(Duration),
    probe: &mut dyn FnMut() -> EndpointAnswer,
) -> (EndpointObservation, Option<BuildIdentity>) {
    for remaining in (0..attempts).rev() {
        let answer = probe();
        if answer.is_reachable() {
            return (EndpointObservation::Answering, answer.into_build());
        }
        if remaining != 0 {
            sleep(ENDPOINT_PROBE_DELAY);
        }
    }
    (EndpointObservation::Silent, None)
}

/// Whether this verb, without claiming anything about the endpoint, names the
/// build of a daemon it found running.
///
/// `start` against a live owner reports "already running" under this client's
/// version, which after an update is not the daemon's. One hello names the
/// daemon's build. It is a single attempt and never a claim of silence: `start`
/// is not asking whether the daemon serves, so a failed hello only leaves the
/// build unnamed.
pub(super) fn build_probe_is_needed(
    command: &PresentationDaemonCommand,
    state: usagi_core::domain::daemon::DaemonState,
) -> bool {
    matches!(command, PresentationDaemonCommand::Start)
        && state == usagi_core::domain::daemon::DaemonState::Alive
}

/// The endpoint observation this command is entitled to, against the recorded
/// owner this data directory names, and the daemon build its hello advertised.
#[coverage(off)] // coverage: reason=composition owner=daemon expires=2027-01-31 tests=bare_daemon_is_idempotent_after_forced_restart
pub(super) fn observed_daemon_endpoint(
    command: &PresentationDaemonCommand,
    data_dir: &Path,
    record: Option<&super::DaemonRecord>,
) -> (EndpointObservation, Option<BuildIdentity>) {
    let observation = record.map_or(
        usagi_core::domain::daemon::DaemonProcessObservation::Unknown,
        |record| ExactProcessControl.observe(record),
    );
    let state = usagi_core::domain::daemon::classify(record, observation);
    if endpoint_probe_is_needed(command, state) {
        return endpoint_observation_within(
            ENDPOINT_PROBE_ATTEMPTS,
            &std::thread::sleep,
            &mut || current_daemon_answer(data_dir),
        );
    }
    let build = if build_probe_is_needed(command, state) {
        current_daemon_answer(data_dir).into_build()
    } else {
        None
    };
    (EndpointObservation::NotObserved, build)
}

/// The daemon build a lifecycle report names, beside this client's own.
pub(super) fn build_observation(daemon: Option<BuildIdentity>) -> Option<BuildObservation> {
    Some(BuildObservation {
        daemon: daemon?,
        client: current_build(),
    })
}

/// Whether the published endpoint completes the mandatory hello. A framed
/// protocol refusal still proves the endpoint is reachable; only a transport
/// failure means a broker may start another daemon.
pub(crate) fn current_daemon_is_reachable(data_dir: &Path) -> bool {
    current_daemon_answer(data_dir).is_reachable()
}

/// Completes the mandatory hello against the published endpoint without
/// sending a request, keeping the build the daemon advertised.
#[coverage(off)] // coverage: reason=real_io owner=daemon expires=2027-01-31 tests=passive_restore_socket_eof_emits_one_reconnect_epoch_and_drop_cancels_watchers
pub(super) fn current_daemon_answer(data_dir: &Path) -> EndpointAnswer {
    let policy = ClientPolicy::tui();
    let clock = SystemClock::new();
    let result = (|| {
        let stream = usagi_daemon::infrastructure::unix_transport::connect_current(data_dir)
            .map_err(|error| ClientError::Unavailable(error.to_string()))?;
        let deadline = deadline_transport(clock, stream, TerminalLaneBudget::CONNECT_MS);
        IpcClient::connect(
            deadline,
            client_incarnation().to_owned(),
            format!("readiness-{}", usagi_core::domain::id::OperationId::new()),
            policy,
            current_build(),
            ClientWorkspace::Unbound,
        )
    })();
    endpoint_answer(result.map(|client| client.server_build().clone()))
}

#[coverage(off)] // coverage: reason=real_io owner=daemon expires=2027-01-31 tests=mcp_e2e
pub(super) fn connect_deadline_client(
    data_dir: &Path,
    policy: ClientPolicy,
    build: BuildIdentity,
    workspace: ClientWorkspace,
    clock: SystemClock,
    budget_ms: u64,
) -> std::io::Result<LaneClient> {
    let (stream, locator) =
        usagi_daemon::infrastructure::unix_transport::connect_active_with_locator(data_dir)?;
    let deadline = deadline_transport(clock, stream, budget_ms);
    let auth = read_generation_client_auth_token(data_dir, &locator.generation.0);
    IpcClient::connect_with_auth(
        deadline,
        client_incarnation().to_owned(),
        format!("{}", std::process::id()),
        policy,
        build,
        workspace,
        auth.as_deref(),
    )
    .map_err(std::io::Error::other)
}

/// A resilient daemon client that enforces the surface [`ClientPolicy`] end to
/// end: each attempt consumes one monotonic deadline budget (connect/handshake,
/// write, response read) and `reconnect_attempts` bounds retries gated by the
/// request's retry eligibility. CLI, MCP, and the TUI's per-request calls use
/// this so a hung daemon cannot block a surface indefinitely.
#[coverage(off)] // coverage: reason=composition owner=daemon expires=2027-01-31 tests=mcp_e2e
pub(crate) fn policy_client(
    policy: ClientPolicy,
) -> Result<impl DaemonClient + Send + use<>, ClientError> {
    policy_client_for(policy, client_workspace())
}

/// Connects a resilient client that declares the workspace selected by a TUI
/// surface, independently of the process-wide opened workspace.
///
/// # Errors
///
/// Returns an error when `root` cannot be resolved to a canonical workspace or
/// when the daemon cannot be bootstrapped and connected within `policy`.
#[coverage(off)] // coverage: reason=composition owner=daemon expires=2027-01-31 tests=one_daemon_adopts_every_selected_workspace_and_refuses_only_the_fenced_one
pub(crate) fn policy_client_for_selected_workspace(
    policy: ClientPolicy,
    root: &Path,
) -> Result<impl DaemonClient + Send + use<>, ClientError> {
    let root = client_result(paths::canonical_workspace_root(root))?;
    policy_client_for(
        policy,
        ClientWorkspace::Selected {
            root: paths::wire_workspace_root(root),
        },
    )
}

pub(super) fn policy_client_for(
    policy: ClientPolicy,
    workspace: ClientWorkspace,
) -> Result<impl DaemonClient + Send + use<>, ClientError> {
    let clock = SystemClock::new();
    let initial = bootstrap_client(&workspace, |data_dir, build| {
        connect_deadline_client(
            data_dir,
            policy,
            build.clone(),
            workspace.clone(),
            clock,
            policy.timeout_ms,
        )
    })?;
    let data_dir = client_result(paths::data_dir())?;
    let build = current_build();
    // Reconnects target the already-running daemon; the initial bootstrap above
    // owns cold-start and rollover, so a plain connect that fails simply exhausts
    // the budget as a typed unavailable rather than churning the daemon.
    let reconnect = move |clock: SystemClock, budget_ms: u64| {
        connect_deadline_client(
            &data_dir,
            policy,
            build.clone(),
            workspace.clone(),
            clock,
            budget_ms,
        )
        .map_err(|error| ClientError::Unavailable(error.to_string()))
    };
    Ok(PolicyClient::new(clock, policy, reconnect, Some(initial)))
}

pub(super) fn client_unavailable(error: anyhow::Error) -> ClientError {
    let message = error.to_string();
    drop(error);
    ClientError::Unavailable(message)
}

pub(super) fn client_result<T>(result: anyhow::Result<T>) -> Result<T, ClientError> {
    result.map_err(client_unavailable)
}

/// Connect a resilient per-request client to the already-running generation
/// without applying bootstrap's artifact replacement decision.
///
/// The rollover controller is itself consuming that decision: asking its
/// control connection to reject the incumbent build would return
/// `RolloverRequired` before it could send the request that performs the
/// rollover.
#[coverage(off)] // coverage: reason=composition owner=daemon expires=2027-01-31 tests=explicit_artifact_replacement_runs_under_one_coalesced_operation
pub(crate) fn existing_policy_client(
    policy: ClientPolicy,
    workspace: ClientWorkspace,
) -> Result<impl DaemonClient, ClientError> {
    let clock = SystemClock::new();
    let data_dir =
        paths::data_dir().map_err(|error| ClientError::Unavailable(error.to_string()))?;
    let build = current_build();
    let deadline = Instant::now() + Duration::from_millis(policy.timeout_ms);
    let initial = loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let budget_ms = u64::try_from(remaining.as_millis())
            .unwrap_or(u64::MAX)
            .max(1);
        match connect_client(
            &data_dir,
            policy,
            build.clone(),
            workspace.clone(),
            |stream| deadline_transport(clock, stream, budget_ms),
        ) {
            Ok(client) => break client,
            Err(error)
                if Instant::now() < deadline
                    && matches!(
                        error.kind(),
                        std::io::ErrorKind::NotFound
                            | std::io::ErrorKind::ConnectionRefused
                            | std::io::ErrorKind::ConnectionReset
                            | std::io::ErrorKind::ConnectionAborted
                            | std::io::ErrorKind::BrokenPipe
                            | std::io::ErrorKind::UnexpectedEof
                            | std::io::ErrorKind::TimedOut
                            | std::io::ErrorKind::WouldBlock
                            | std::io::ErrorKind::Other
                    ) =>
            {
                // A just-refused rollover can still be releasing its temporary
                // handshake/routing barrier when the next deliberate lifecycle
                // command arrives. Re-observe the exact current owner within
                // the original CLI deadline; never bootstrap or replace here.
                RealSleeper.sleep();
            }
            Err(error) => return Err(ClientError::Unavailable(error.to_string())),
        }
    };
    let reconnect = move |clock: SystemClock, budget_ms: u64| {
        connect_client(
            &data_dir,
            policy,
            build.clone(),
            workspace.clone(),
            |stream| deadline_transport(clock, stream, budget_ms),
        )
        .map_err(|error| ClientError::Unavailable(error.to_string()))
    };
    Ok(PolicyClient::new(clock, policy, reconnect, Some(initial)))
}

/// Connects to the currently published daemon without applying the build
/// replacement policy. Diagnostic and managed-update callers use this narrow
/// lane when cold-start or artifact replacement would change the state being
/// observed.
#[coverage(off)] // coverage: reason=composition owner=daemon expires=2027-01-31 tests=doctor_reports_real_diagnostics
pub(crate) fn diagnostic_client(
    policy: ClientPolicy,
    unbound: bool,
) -> Result<LaneClient, ClientError> {
    let data_dir =
        paths::data_dir().map_err(|error| ClientError::Unavailable(error.to_string()))?;
    connect_deadline_client(
        &data_dir,
        policy,
        current_build(),
        if unbound {
            ClientWorkspace::Unbound
        } else {
            client_workspace()
        },
        SystemClock::new(),
        policy.timeout_ms,
    )
    .map_err(|error| ClientError::Unavailable(error.to_string()))
}

/// Repairs non-lifecycle state (`0700` data/daemon directories, `0600` settings
/// file, and stale crashed-daemon endpoint locator) without starting, stopping,
/// or restarting any daemon or Agent process.
pub(crate) fn repair_non_lifecycle_doctor_state(data_dir: &Path) {
    repair_doctor_data_dir(data_dir);
    let daemon_dir = data_dir.join("daemon");
    if daemon_dir.is_dir()
        && !current_daemon_is_reachable(data_dir)
        && let Ok(_bootstrap) = lock_private_exclusive(
            &daemon_dir.join("bootstrap.lock"),
            "bootstrap lock",
            PrivateLockModePolicy::OwnerLegacy0644,
            PrivateLockWait::BOOTSTRAP,
        )
        && let Ok(_lifecycle) = acquire_lifecycle_lock_io_within(data_dir, PrivateLockWait::RECORD)
    {
        if super::recovery::repair_registry(data_dir).is_err() {
            return;
        }
        let _ = recover_stale_client_endpoint(data_dir);
        let absence = FileInstanceLock {
            path: daemon_dir.join("daemon.lock"),
            held: RefCell::new(None),
        };
        let store = DaemonRecordStore::new(FsRecordFile {
            path: daemon_dir.join("daemon.json"),
        });
        if absence.acquire().unwrap_or(false) {
            let record = store.load().ok().flatten();
            // The stale recovery above already reclaimed a record whose owner
            // is gone or cannot be observed, with the instance lock as its
            // authority. What reaches this point is a record that names a live
            // process, which stays, or one that recovery could not retire: of
            // those, only a provably gone owner is residue here.
            let retained = record.as_ref().is_some_and(|expected| {
                !matches!(
                    usagi_core::domain::daemon::classify(
                        Some(expected),
                        ExactProcessControl.observe(expected),
                    ),
                    usagi_core::domain::daemon::DaemonState::Stale(_)
                )
            });
            if !retained {
                let _ = super::recovery::quarantine_broken_plan(data_dir);
                if read_locator(&daemon_dir).is_err() {
                    let _ = usagi_daemon::infrastructure::unix_transport::remove_current_locator(
                        data_dir,
                    );
                }
                let live = live_generation_endpoints(data_dir);
                let preserve = |generation: &str| live.contains(generation);
                let _ = retire_stale_current_preserving(data_dir, &preserve);
                let record_path = daemon_dir.join("daemon.json");
                if std::fs::symlink_metadata(&record_path)
                    .is_ok_and(|meta| meta.file_type().is_file())
                {
                    let _ = std::fs::remove_file(&record_path);
                }
            }
        }
    }
}

#[cfg(unix)]
pub(super) fn repair_owned_node_permissions(path: &Path, is_dir: bool, mode: u32) {
    use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _};
    // SAFETY: `geteuid` takes no pointers and merely reads the process's effective UID.
    let euid = unsafe { libc::geteuid() };
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return;
    };
    let valid_kind = if is_dir {
        meta.is_dir()
    } else {
        meta.is_file() && meta.nlink() == 1
    };
    if meta.file_type().is_symlink() || meta.uid() != euid || !valid_kind {
        return;
    }
    let flags = libc::O_NOFOLLOW
        | libc::O_CLOEXEC
        | if is_dir {
            libc::O_DIRECTORY
        } else {
            libc::O_NONBLOCK
        };
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(flags)
        .open(path)
        .or_else(|_| {
            // An owner that lost its own read bit cannot open the node, so the
            // mode has to be restored by path first.
            chmod_no_follow(path, mode)?;
            std::fs::OpenOptions::new()
                .read(true)
                .custom_flags(flags)
                .open(path)
        });
    // Only the exact inode observed above gets its final mode; a node swapped
    // in between the observation and the open is not repaired through the
    // descriptor. The by-path restore above cannot follow a link, and the
    // kernel refuses it for a node this user does not own.
    let _ = file
        .ok()
        .filter(|file| {
            file.metadata().is_ok_and(|opened| {
                opened.dev() == meta.dev()
                    && opened.ino() == meta.ino()
                    && opened.uid() == euid
                    && (is_dir || opened.nlink() == 1)
            })
        })
        .map(|file| file.set_permissions(std::fs::Permissions::from_mode(mode)));
}

/// `chmod` that refuses to follow a symlink at the final component, so a node
/// swapped for a link after it was inspected cannot redirect the mode change.
#[cfg(unix)]
// 呼び出し側は通常の permission bit だけを渡すため、mode_t が u32 より狭い target でも桁は失われない。
#[allow(clippy::cast_possible_truncation)]
pub(super) fn chmod_no_follow(path: &Path, mode: u32) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt as _;
    let path = std::ffi::CString::new(path.as_os_str().as_bytes())?;
    let mode = mode as libc::mode_t;
    // SAFETY: `path` is a live NUL-terminated string and `mode` holds only
    // ordinary permission bits.
    let status = unsafe {
        libc::fchmodat(
            libc::AT_FDCWD,
            path.as_ptr(),
            mode,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    (status == 0)
        .then_some(())
        .ok_or_else(std::io::Error::last_os_error)
}

pub(crate) fn repair_doctor_data_dir(data_dir: &Path) {
    let daemon_dir = data_dir.join("daemon");
    #[cfg(unix)]
    {
        for dir in [data_dir, daemon_dir.as_path()] {
            repair_owned_node_permissions(dir, true, 0o700);
        }
        for file in [
            data_dir.join("settings.json"),
            daemon_dir.join("current.json"),
        ] {
            repair_owned_node_permissions(&file, false, 0o600);
        }
    }
    if data_dir.is_dir() {
        let _ = ensure_private_dir(data_dir);
    }
    if daemon_dir.is_dir() {
        let _ = ensure_private_dir(&daemon_dir);
    }
}

/// Cross-process lifecycle custody for one managed update synchronization.
///
/// The updater holds both client bootstrap and explicit lifecycle custody from
/// its final daemon observation through replacement and serving verification.
/// Neither ordinary bootstrap nor a concurrent stop/restart can interleave
/// those steps. When absence was observed, the singleton lock is held too so a
/// direct serve cannot publish until the no-op synchronization has linearized.
pub(crate) struct ManagedUpdateLock {
    _bootstrap: LockedPrivateFile,
    lifecycle: LockedPrivateFile,
    _absence: Option<FileInstanceLock>,
}

/// Observe the exact published owner without cold-starting one, while holding
/// the lifecycle locks needed to keep that observation stable.
///
/// A stale crash record is recovered under the same bootstrap lock. `None`
/// means the singleton lock proved that no daemon is active; a live but not yet
/// reachable owner remains an error rather than being mistaken for absence.
#[coverage(off)] // coverage: reason=real_io owner=daemon expires=2027-01-31 tests=managed_update_with_a_live_generic_pty_keeps_the_draining_owner
pub(crate) fn managed_update_diagnostic_client(
    policy: ClientPolicy,
) -> Result<(ManagedUpdateLock, Option<LaneClient>), ClientError> {
    let data_dir = client_result(paths::data_dir())?;
    let bootstrap = acquire_bootstrap_lock(&data_dir)?;
    let lifecycle = acquire_lifecycle_lock_io_within(&data_dir, PrivateLockWait::LIFECYCLE)
        .map_err(|error| map_bootstrap_lock_error(&error))?;
    if read_pending_daemon_agent_restart(&data_dir)
        .map_err(|error| ClientError::Lifecycle(error.to_string()))?
        .is_some()
    {
        return Err(ClientError::Lifecycle(
            "an earlier daemon Agent restart is still recovering; daemon synchronization was deferred"
                .to_owned(),
        ));
    }
    let connect = || {
        connect_deadline_client(
            &data_dir,
            policy,
            current_build(),
            ClientWorkspace::Unbound,
            SystemClock::new(),
            policy.timeout_ms,
        )
    };
    match connect() {
        Ok(client) => Ok((
            ManagedUpdateLock {
                _bootstrap: bootstrap,
                lifecycle,
                _absence: None,
            },
            Some(client),
        )),
        Err(connect_error) => {
            match recover_stale_client_endpoint(&data_dir)
                .map_err(|error| ClientError::Unavailable(error.to_string()))?
            {
                bootstrap::StaleRecovery::OwnerActive => {
                    // Authored for the operator, so it travels as a lifecycle
                    // failure: the transport arm renders a fixed line and this
                    // explanation — the one that says the daemon is there but
                    // not answering — would never reach them.
                    return Err(ClientError::Lifecycle(
                        "daemon owner is active but its endpoint is not ready; \
                         check `usagi daemon status`"
                            .into(),
                    ));
                }
                bootstrap::StaleRecovery::Recovered | bootstrap::StaleRecovery::NotProven => {}
            }
            let absence = FileInstanceLock {
                path: data_dir.join("daemon").join("daemon.lock"),
                held: RefCell::new(None),
            };
            if !absence
                .acquire()
                .map_err(|error| ClientError::Unavailable(error.to_string()))?
            {
                return Err(ClientError::Lifecycle(
                    "daemon owner became active during managed update synchronization".into(),
                ));
            }
            let store = DaemonRecordStore::new(FsRecordFile {
                path: data_dir.join("daemon").join("daemon.json"),
            });
            let record = store
                .load()
                .map_err(|error| ClientError::Unavailable(error.to_string()))?;
            let current = data_dir.join("daemon").join("current.json").is_file();
            if record.is_some() || current {
                return Err(ClientError::Lifecycle(format!(
                    "daemon absence could not be proved after endpoint failure: {connect_error}"
                )));
            }
            Ok((
                ManagedUpdateLock {
                    _bootstrap: bootstrap,
                    lifecycle,
                    _absence: Some(absence),
                },
                None,
            ))
        }
    }
}

/// A workspace-bound daemon client for a background observation lane.
///
/// It is [`policy_client`] without the bootstrap: same declared workspace, same
/// end-to-end deadline and reconnect budget, but it only connects to a daemon
/// that is already running. That is what makes it safe to hold resident on a
/// pump thread — a lane that observes every few hundred milliseconds must never
/// take the shared `bootstrap.lock`, spawn a lifecycle subprocess, or sleep out
/// a readiness wait, because doing so at that cadence serialises every other
/// client on this machine (#551).
///
/// Cold-start authority therefore stays with the surfaces that act on the user's
/// behalf: workspace entry, and the session-lifecycle lane that may retry it a
/// bounded number of times. Without a running daemon an observation lane simply
/// reports the failure and backs off.
#[coverage(off)] // coverage: reason=composition owner=daemon expires=2027-01-31 tests=cli_tui_pty
pub(crate) fn attached_client(
    policy: ClientPolicy,
    selected_root: Option<&Path>,
) -> Result<impl DaemonClient + Send + use<>, ClientError> {
    let clock = SystemClock::new();
    let data_dir = client_result(paths::data_dir())?;
    let build = current_build();
    let workspace = attached_client_workspace(selected_root, client_workspace())?;
    let connect = move |clock: SystemClock, budget_ms: u64| {
        connect_deadline_client(
            &data_dir,
            policy,
            build.clone(),
            workspace.clone(),
            clock,
            budget_ms,
        )
        .map_err(|error| ClientError::Unavailable(error.to_string()))
    };
    let initial = connect(clock, policy.timeout_ms)?;
    Ok(PolicyClient::new(clock, policy, connect, Some(initial)))
}

pub(super) fn attached_client_workspace(
    selected_root: Option<&Path>,
    fallback: ClientWorkspace,
) -> Result<ClientWorkspace, ClientError> {
    match selected_root {
        Some(root) => {
            let root = client_result(paths::canonical_workspace_root(root))?;
            Ok(ClientWorkspace::Selected {
                root: paths::wire_workspace_root(root),
            })
        }
        None => Ok(fallback),
    }
}

// ------------------------------------------------- owner generation routing

/// This process's client-side view of the generations it may address.
///
/// The registry and the current locator are files, so reading them per request
/// would put a directory traversal and two `open`/`read` pairs on the IPC hot
/// path — the exact cost that had to be removed from the daemon's own PTY path
/// (#555). One [`RouteCache`] per process reads them on the first owner
/// resolution and then only when it has a reason to: a resolution that fails, or
/// [`invalidate_routes`] after the endpoint it named turned out not to be that
/// generation's. Reusing an already open lane resolves nothing at all.
///
/// The directory is bound to the first caller's data directory. That is the same
/// directory every other lane in this process uses ([`paths::data_dir`] is
/// process-stable), so there is no second authority to disagree with.
#[coverage(off)] // coverage: reason=composition owner=daemon expires=2027-01-31 tests=one_published_generation_routes_to_the_same_endpoint_and_refuses_an_unknown_owner
pub(super) fn route_cache(
    data_dir: &Path,
) -> &'static Mutex<usagi_core::infrastructure::owner_routing::RouteCache> {
    static CACHE: OnceLock<Mutex<usagi_core::infrastructure::owner_routing::RouteCache>> =
        OnceLock::new();
    CACHE.get_or_init(|| {
        Mutex::new(usagi_core::infrastructure::owner_routing::RouteCache::new(
            usagi_daemon::infrastructure::generation_registry::TrustedGenerationDirectory::new(
                data_dir,
            ),
        ))
    })
}

/// Report that the routing snapshot may no longer describe reality, so the next
/// owner resolution re-reads the durable records.
///
/// A client cannot observe a handoff by itself. What it can observe is that the
/// endpoint the snapshot named did not answer, or answered as a *different*
/// generation. That is the evidence this turns into a re-read, which keeps the
/// read off the per-request path without letting the snapshot outlive a
/// generation change indefinitely.
#[coverage(off)] // coverage: reason=composition owner=daemon expires=2027-01-31 tests=one_published_generation_routes_to_the_same_endpoint_and_refuses_an_unknown_owner
pub(crate) fn invalidate_routes() {
    let Ok(data_dir) = paths::data_dir() else {
        return;
    };
    if let Ok(mut cache) = route_cache(&data_dir).lock() {
        cache.invalidate();
    }
}

/// Resolve the endpoint of the generation that owns a terminal, fail closed.
///
/// A `TerminalRef` names its owner, and only the daemon-written records may turn
/// that name into an address. An owner that is not in the trusted set — never
/// registered, already retired, or forged — is a typed `stale_target`; it is
/// never answered with the active endpoint, because the active generation would
/// happily serve a *different* terminal that merely shares a name.
#[coverage(off)] // coverage: reason=composition owner=daemon expires=2027-01-31 tests=one_published_generation_routes_to_the_same_endpoint_and_refuses_an_unknown_owner
pub(super) fn owner_endpoint(
    generation: usagi_core::domain::id::DaemonGeneration,
) -> Result<usagi_core::infrastructure::owner_routing::TrustedEndpoint, ClientError> {
    let data_dir =
        paths::data_dir().map_err(|error| ClientError::Unavailable(error.to_string()))?;
    let mut cache = route_cache(&data_dir)
        .lock()
        .map_err(|_| ClientError::Unavailable("generation routing cache is poisoned".into()))?;
    cache
        .owner(generation)
        .map_err(|error| error.to_client_error())
}

/// One lane, together with the role of the generation it reached.
pub(crate) struct OwnerLane {
    pub(crate) client: LaneClient,
    pub(crate) role: usagi_core::infrastructure::ipc::GenerationRole,
}

#[coverage(off)] // coverage: reason=composition owner=daemon expires=2027-01-31 tests=owner_addressed_requests_route_to_their_reference_and_the_rest_are_refused
impl OwnerLane {
    /// Whether this lane reached the generation that currently holds `current`.
    pub(crate) fn is_active(&self) -> bool {
        self.role == usagi_core::infrastructure::ipc::GenerationRole::Active
    }
}

/// Open a lane to the exact generation that owns a terminal.
///
/// The two roles take deliberately different paths:
///
/// | owner role | path |
/// |---|---|
/// | active | [`client`] — the published locator, the bootstrap that may cold-start a daemon, and the exact-owner process fence, all unchanged |
/// | draining | [`connect_generation`] on that generation's own verified socket, with no bootstrap at all |
///
/// A draining generation is never cold-started and never re-published, so
/// starting a daemon because it did not answer would produce a *different*
/// daemon rather than the owner that was asked for. It is reached over its own
/// socket or not at all.
///
/// With one generation published — every build that cannot yet roll over — the
/// resolution always lands on `Active`, so this is the connection [`client`] has
/// always made, over the same locator and behind the same fences.
///
/// Whichever path is taken, the peer must then **say** it is the generation that
/// was asked for before the lane is handed out. That is what makes a stale
/// snapshot harmless: resolving an owner the records no longer name as active
/// would otherwise hand back a lane onto the daemon that replaced it, keyed as
/// if it were the old one. A mismatch refuses the lane and marks the snapshot
/// stale, so the next resolution reads the records again and answers with the
/// typed refusal the reference deserves.
///
/// [`connect_generation`]: usagi_daemon::infrastructure::unix_transport::connect_generation
#[coverage(off)] // coverage: reason=composition owner=daemon expires=2027-01-31 tests=one_published_generation_routes_to_the_same_endpoint_and_refuses_an_unknown_owner
pub(crate) fn owner_client(
    policy: ClientPolicy,
    generation: usagi_core::domain::id::DaemonGeneration,
    connect_budget_ms: u64,
) -> Result<OwnerLane, ClientError> {
    let endpoint = owner_endpoint(generation)?;
    let opened = if endpoint.role == usagi_core::infrastructure::ipc::GenerationRole::Active {
        client(policy, connect_budget_ms)
    } else {
        connect_draining(policy, &endpoint, connect_budget_ms)
    };
    let opened = opened.inspect_err(|_| {
        // The endpoint the snapshot named could not be reached. Either the owner
        // is momentarily unavailable or the records have moved on; a re-read is
        // the only way to tell, and it happens on the next resolution rather
        // than on this failed one.
        invalidate_routes();
    })?;
    if opened.daemon_generation().0 != generation.as_str() {
        invalidate_routes();
        return Err(
            usagi_core::infrastructure::owner_routing::RoutingError::UnknownGeneration(generation)
                .to_client_error(),
        );
    }
    Ok(OwnerLane {
        client: opened,
        role: endpoint.role,
    })
}

/// Connect one draining generation over its own socket.
///
/// The handshake is the ordinary one: a draining generation has no `current`
/// locator entry and no active record to bind to, so the active path's
/// process-start fence cannot apply. What replaces it is the endpoint check —
/// the socket is re-derived and re-verified as that generation's own private
/// endpoint by `connect_generation` — plus the generation the peer names, which
/// [`owner_client`] checks for both roles alike.
#[coverage(off)] // coverage: reason=real_io owner=daemon expires=2027-01-31 tests=a_draining_generation_refuses_control_and_still_serves_its_own_terminals
pub(super) fn connect_draining(
    policy: ClientPolicy,
    endpoint: &usagi_core::infrastructure::owner_routing::TrustedEndpoint,
    connect_budget_ms: u64,
) -> Result<LaneClient, ClientError> {
    let data_dir =
        paths::data_dir().map_err(|error| ClientError::Unavailable(error.to_string()))?;
    let stream =
        usagi_daemon::infrastructure::unix_transport::connect_generation(&data_dir, endpoint)
            .map_err(|error| ClientError::Unavailable(error.to_string()))?;
    let auth = read_generation_client_auth_token(&data_dir, &endpoint.generation.as_str());
    IpcClient::connect_with_auth(
        deadline_transport(SystemClock::new(), stream, connect_budget_ms),
        client_incarnation().to_owned(),
        format!("{}", std::process::id()),
        policy,
        current_build(),
        client_workspace(),
        auth.as_deref(),
    )
}

/// Requests and performs an intentional replacement of the running daemon
/// artifact.
///
/// The trigger is derived first, effect free, from the two advertised artifact
/// identities; the replacement it keys is then carried out on exactly the path
/// `usagi daemon restart` takes, so a build/update swap can never reach a
/// `stop` → fresh `start` the manual verb is guarded against.
#[coverage(off)] // coverage: reason=composition owner=daemon expires=2027-01-31 tests=explicit_artifact_replacement_runs_under_one_coalesced_operation
pub(crate) fn replace_running_daemon(
    out: &mut dyn Write,
    policy: ClientPolicy,
    force: bool,
    info: &AppInfo,
) -> std::io::Result<Result<(), ClientError>> {
    let (_bootstrap, trigger) = match request_replacement(policy) {
        Ok(prepared) => prepared,
        Err(error) => return Ok(Err(error)),
    };
    run(
        out,
        CliDaemonCommand::Restart {
            restart_agents: false,
            force,
        },
        info,
        Some(trigger.operation_id),
    )
    .map(Ok)
}

/// Replace a published daemon while the managed updater already holds the
/// bootstrap and lifecycle locks returned by
/// [`managed_update_diagnostic_client`].
#[coverage(off)] // coverage: reason=real_io owner=daemon expires=2027-01-31 tests=managed_update_with_a_live_generic_pty_keeps_the_draining_owner
pub(crate) fn replace_running_daemon_during_update(
    out: &mut dyn Write,
    policy: ClientPolicy,
    info: &AppInfo,
    lock: &ManagedUpdateLock,
    restart_agents: bool,
) -> std::io::Result<Result<(), ClientError>> {
    let operation = if restart_agents {
        manual_operation_id(&current_build(), runtime_channel())
    } else {
        match request_replacement_while_locked(policy) {
            Ok(trigger) => Some(trigger.operation_id),
            Err(error) => return Ok(Err(error)),
        }
    };
    run_with_lifecycle_custody(
        out,
        CliDaemonCommand::Restart {
            restart_agents,
            force: false,
        },
        info,
        operation,
        Some(&lock.lifecycle),
    )
    .map(Ok)
}

/// Requests intentional replacement of the currently running daemon artifact.
/// This only creates the deterministic trigger; it never sends a stop signal or
/// spawns a second daemon. [`replace_running_daemon`] consumes it.
#[coverage(off)] // coverage: reason=composition owner=daemon expires=2027-01-31 tests=explicit_artifact_replacement_runs_under_one_coalesced_operation
pub(super) fn request_replacement(
    policy: ClientPolicy,
) -> Result<(LockedPrivateFile, BuildRolloverTrigger), ClientError> {
    let data_dir =
        paths::data_dir().map_err(|error| ClientError::Unavailable(error.to_string()))?;
    let bootstrap = acquire_bootstrap_lock(&data_dir)?;
    request_replacement_while_locked(policy).map(|trigger| (bootstrap, trigger))
}

pub(super) fn runtime_channel() -> &'static str {
    runtime_channel_for(paths::runtime_mode())
}

pub(super) const fn runtime_channel_for(mode: paths::RuntimeMode) -> &'static str {
    match mode {
        paths::RuntimeMode::Production => "production",
        paths::RuntimeMode::Development => "development",
        paths::RuntimeMode::Local => "local",
    }
}

/// Reclaims an unreachable endpoint only after proving that no daemon owns the
/// lifecycle singleton and that the exact durable record has not changed.
///
/// The caller holds `bootstrap.lock`, so only one ordinary client may cross
/// this recovery/start boundary. `daemon.lock` is the authoritative process
/// ownership proof: unlike a raw PID probe it remains safe when a PID has been
/// reused, and this path never signals a process. The record's exact identity
/// fields are part of the whole-record equality fence below.
///
/// The reclaim verdict comes from the domain
/// [`classify`](usagi_core::domain::daemon::classify), the same decision the
/// `stop` / `start` / `restart` lifecycle commands make, so one observation can
/// never mean "reclaimable" here and "refuse" there.
pub(super) fn recover_stale_client_endpoint(
    data_dir: &Path,
) -> std::io::Result<bootstrap::StaleRecovery> {
    recover_stale_client_endpoint_with(data_dir, InstanceLock::acquire, || {})
}

#[coverage(off)] // coverage: reason=generic_monomorphization owner=daemon expires=2027-01-31 tests=ordinary_client_recovers_a_sigkilled_daemon_without_manual_lifecycle
pub(super) fn recover_stale_client_endpoint_with(
    data_dir: &Path,
    acquire: impl FnOnce(&FileInstanceLock) -> std::io::Result<bool>,
    after_lock: impl FnOnce(),
) -> std::io::Result<bootstrap::StaleRecovery> {
    let daemon_dir = data_dir.join("daemon");
    let store = DaemonRecordStore::new(FsRecordFile {
        path: daemon_dir.join("daemon.json"),
    });
    let Some(expected) = store.load()? else {
        return Ok(bootstrap::StaleRecovery::NotProven);
    };
    let lock = FileInstanceLock {
        path: daemon_dir.join("daemon.lock"),
        held: RefCell::new(None),
    };
    if !acquire(&lock)? {
        // A live or starting owner still holds the authoritative singleton.
        // Preserve every artifact and let bootstrap perform bounded reconnects
        // instead of launching a competing daemon.
        return Ok(bootstrap::StaleRecovery::OwnerActive);
    }
    after_lock();
    if store.load()?.as_ref() != Some(&expected) {
        return Ok(bootstrap::StaleRecovery::NotProven);
    }
    match usagi_core::domain::daemon::classify(
        Some(&expected),
        ExactProcessControl.observe(&expected),
    ) {
        // A stale owner is process-verified gone. An unverified legacy PID is
        // not signal authority, but this callback is entered only after a
        // validated current locator was unreachable. In both cases the held
        // singleton lock is reclaim authority: after the exact-record recheck,
        // no active owner can be displaced and no PID is addressed.
        usagi_core::domain::daemon::DaemonState::Stale(_)
        | usagi_core::domain::daemon::DaemonState::Unverified => {}
        usagi_core::domain::daemon::DaemonState::Alive => {
            return Ok(bootstrap::StaleRecovery::OwnerActive);
        }
        usagi_core::domain::daemon::DaemonState::Absent => {
            return Ok(bootstrap::StaleRecovery::NotProven);
        }
    }

    // A promoted standby may not hold `daemon.lock` yet after its predecessor
    // exits; keep a live verified active generation intact.
    if let Ok(Some(document)) = read_registry_document(data_dir)
        && let Some(active) = document.active()
        && observe_generation_process(&active.process)
            == ProcessObservation::VerifiedAlive(active.process.clone())
    {
        return Ok(bootstrap::StaleRecovery::OwnerActive);
    }

    // Socket-first retirement and current.lock provide the endpoint commit
    // fence. The record remains present on every cleanup error.
    //
    // The instance lock this path holds excludes another *active* daemon, not a
    // standby — which holds no lock and whose live socket is therefore
    // indistinguishable on the filesystem from a crashed generation's leftover.
    // Sweeping it would leave the registry naming a verified successor nobody
    // accepts on, so the same durable answer the daemon-side sweep uses applies
    // here.
    let live = live_generation_endpoints(data_dir);
    retire_stale_current_preserving(data_dir, &|generation| live.contains(generation))?;
    if store.clear_if(&expected)? {
        Ok(bootstrap::StaleRecovery::Recovered)
    } else {
        Ok(bootstrap::StaleRecovery::NotProven)
    }
}

pub(crate) fn current_build() -> BuildIdentity {
    // The artifact identity is a compile-time constant baked in by `build.rs`
    // from this binary's source/tree, profile, and target. It is therefore
    // immutable for the process lifetime and never re-read from disk, so an
    // atomic replacement of the executable path cannot change what a running
    // daemon advertises. `build.rs` leaves the source id empty when it cannot
    // uniquely identify the source, which keeps the identity fail-safe unknown.
    #[cfg(debug_assertions)]
    let source_id = std::env::var("USAGI_TEST_BUILD_SOURCE_ID")
        .unwrap_or_else(|_| env!("USAGI_BUILD_SOURCE_ID").to_owned());
    #[cfg(not(debug_assertions))]
    let source_id = env!("USAGI_BUILD_SOURCE_ID").to_owned();
    usagi_core::infrastructure::ipc::build_identity(
        env!("CARGO_PKG_VERSION"),
        env!("USAGI_BUILD_COMMIT"),
        env!("USAGI_BUILD_TARGET"),
        env!("USAGI_BUILD_PROFILE"),
        &source_id,
    )
}
/// Connects one exact-owner-verified daemon session. `arm` wraps the accepted
/// socket in the transport the caller's lane runs over; it is applied only after
/// the peer's process-start identity, record and generation have been observed,
/// so the fence is identical for every lane.
#[coverage(off)] // coverage: reason=generic_monomorphization owner=daemon expires=2027-01-31 tests=one_published_generation_routes_to_the_same_endpoint_and_refuses_an_unknown_owner
pub(super) fn connect_client<S: Read + Write>(
    data_dir: &Path,
    policy: ClientPolicy,
    build: BuildIdentity,
    workspace: ClientWorkspace,
    arm: impl FnOnce(std::os::unix::net::UnixStream) -> S,
) -> std::io::Result<IpcClient<S>> {
    let daemon = data_dir.join("daemon");
    let (stream, locator) =
        usagi_daemon::infrastructure::unix_transport::connect_active_with_locator(data_dir)?;
    let store = DaemonRecordStore::new(FsRecordFile {
        path: daemon.join("daemon.json"),
    });
    let expected = store.load()?.ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "daemon process record is unavailable",
        )
    })?;
    let peer = peer_pid(&stream)?;
    let auth = read_generation_client_auth_token(data_dir, &locator.generation.0);
    IpcClient::connect_expected_owner(
        arm(stream),
        client_incarnation().to_owned(),
        format!("{}", std::process::id()),
        policy,
        build,
        workspace,
        &expected,
        &locator.generation,
        peer,
        ExactProcessControl.observe(&expected),
        auth.as_deref(),
    )
    .map_err(std::io::Error::other)
}
/// Build the lifecycle child that starts (or restarts) the daemon.
///
/// A daemon takes authority over the workspace of its start-up working directory
/// ([5. daemon](../../document/05-daemon.md)), so a client that is opening a
/// workspace starts the daemon *in* that workspace. Without this, opening
/// `~/project` from `~` would cold-start a daemon bound to `~` and then be
/// refused by the very fence that connection declares.
pub(super) fn lifecycle_command(
    exe: &Path,
    args: &[&str],
    opened: Option<&Path>,
    home: Option<&std::ffi::OsStr>,
) -> std::io::Result<std::process::Command> {
    let mut child = std::process::Command::new(exe);
    child
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    if let Some(opened) = opened {
        crate::runtime::anchor_relative_data_home(&mut child, home)?;
        child.current_dir(opened);
    }
    Ok(child)
}

#[coverage(off)] // coverage: reason=real_io owner=daemon expires=2027-01-31 tests=daemon_lifecycle_recovers_a_crash_record_whose_pid_was_reused
pub(super) fn run_lifecycle(exe: &Path, command: &str, workspace: &Path) -> std::io::Result<()> {
    run_lifecycle_with(exe, &["daemon", command], command, workspace)
}

#[coverage(off)] // coverage: reason=real_io owner=daemon expires=2027-01-31 tests=daemon_lifecycle_recovers_a_crash_record_whose_pid_was_reused
pub(super) fn run_lifecycle_with(
    exe: &Path,
    args: &[&str],
    command: &str,
    workspace: &Path,
) -> std::io::Result<()> {
    let output = lifecycle_command(
        exe,
        args,
        Some(workspace),
        std::env::var_os(paths::DATA_DIR_ENV).as_deref(),
    )?
    .output()?;
    output.status.success().then_some(()).ok_or_else(|| {
        std::io::Error::other(lifecycle_failure_message(
            command,
            &output.stderr,
            &output.stdout,
        ))
    })
}

pub(super) fn lifecycle_failure_message(command: &str, stderr: &[u8], stdout: &[u8]) -> String {
    let detail = [stderr, stdout]
        .into_iter()
        .map(|bytes| String::from_utf8_lossy(bytes))
        .map(|message| message.trim().to_owned())
        .find(|message| !message.is_empty());
    detail.map_or_else(
        || format!("daemon {command} failed"),
        |detail| format!("daemon {command} failed: {detail}"),
    )
}

/// Ensures that an active daemon endpoint exists before an interactive TUI is
/// shown. TUI operations still acquire their own client connection.
///
/// This readiness probe sends no request, so it declares no workspace: the entry
/// screens that need it (`usagi hop`'s Recent list, `usagi open <path>`) are
/// workspace switchers that must keep working from any directory. The
/// workspace-bound connections those screens make afterwards carry their own
/// declaration and are fenced there.
#[coverage(off)] // coverage: reason=composition owner=daemon expires=2027-01-31 tests=cli_daemon_request_autostarts_without_manual_daemon_start
pub(crate) fn ensure_ready() -> Result<(), ClientError> {
    client_for(
        ClientPolicy::tui(),
        &ClientWorkspace::Unbound,
        ClientPolicy::tui().timeout_ms,
    )
    .map(|_| ())
}
