//! 一定時間 idle な generic terminal の自動 close を固定するテスト。時刻は retention の clock を注入する。

use super::*;
use std::sync::{
    Arc,
    atomic::{AtomicI64, Ordering},
};
use usagi_core::domain::{clock::WallClock, id::ConnectionId, terminal_retention::RetentionBudget};

const HOUR_MS: i64 = 3_600_000;
const DAY: Duration = Duration::from_hours(24);

struct FakeClock(Arc<AtomicI64>);

impl WallClock for FakeClock {
    fn now(&self) -> chrono::DateTime<chrono::Utc> {
        chrono::DateTime::from_timestamp_millis(self.0.load(Ordering::SeqCst)).unwrap()
    }
}

/// A PTY whose foreground group and reap outcome each test scripts per terminal.
#[derive(Default)]
struct IdlePty {
    /// What the PTY reports for a terminal; absent means the shell is at its
    /// prompt.
    foreground: BTreeMap<String, Option<bool>>,
    unreapable: BTreeSet<String>,
    reaped: Vec<TerminalRef>,
}

impl GenericPtySpawner for IdlePty {
    fn spawn(
        &mut self,
        _: &ResolvedTerminalLaunch,
        _: &TerminalRef,
        _: Geometry,
    ) -> Result<ProcessIdentity, SpawnFailure> {
        Ok(process())
    }

    fn terminate_reap(&mut self, terminal: &TerminalRef) -> Result<(), GenericTerminateReapError> {
        if self.unreapable.contains(&terminal.terminal_id.as_str()) {
            return Err(GenericTerminateReapError);
        }
        self.reaped.push(terminal.clone());
        Ok(())
    }

    fn shell_is_foreground(&mut self, terminal: &TerminalRef) -> Option<bool> {
        self.foreground
            .get(&terminal.terminal_id.as_str())
            .copied()
            .unwrap_or(Some(true))
    }
}

struct Fixture {
    coordinator: GenericTerminalCoordinator,
    store: Store,
    pty: IdlePty,
    now: Arc<AtomicI64>,
}

impl Fixture {
    fn new() -> Self {
        let now = Arc::new(AtomicI64::new(1_000 * HOUR_MS));
        Self {
            coordinator: GenericTerminalCoordinator::with_retention(
                8,
                64 * 1024,
                64,
                SharedTerminalRetention::with_budget_and_clock(
                    RetentionBudget::default(),
                    Arc::new(FakeClock(Arc::clone(&now))),
                ),
            ),
            store: Store::default(),
            pty: IdlePty::default(),
            now,
        }
    }

    fn advance_hours(&self, hours: i64) {
        self.now.fetch_add(hours * HOUR_MS, Ordering::SeqCst);
    }

    fn launch(&mut self) -> TerminalRef {
        let request = request();
        let (terminal, fence) = refs(&request);
        self.coordinator
            .launch(
                &request,
                terminal.clone(),
                fence,
                Geometry { cols: 80, rows: 24 },
                &mut Resolver,
                &mut self.store,
                &mut self.pty,
            )
            .unwrap();
        terminal
    }

    fn pass(&mut self) -> IdleTerminalCloseReport {
        self.coordinator
            .close_idle_terminals(DAY, &mut self.store, &mut self.pty)
    }

    fn closed(&mut self) -> Vec<TerminalRef> {
        let report = self.pass();
        assert_eq!(report.deferred, 0);
        report
            .closed
            .into_iter()
            .map(|closed| closed.terminal)
            .collect()
    }

    fn state(&self, terminal: &TerminalRef) -> Option<TerminalRuntimeState> {
        self.coordinator
            .records()
            .find(|record| record.terminal == *terminal)
            .map(|record| record.state)
    }
}

#[test]
fn a_forgotten_shell_is_closed_once_the_threshold_passes_and_releases_everything() {
    let mut fixture = Fixture::new();
    let terminal = fixture.launch();
    assert_eq!(fixture.coordinator.occupied_slots(), 1);
    assert_ne!(fixture.coordinator.terminals.retained_screen_cells(), 0);

    fixture.advance_hours(23);
    assert_eq!(fixture.pass(), IdleTerminalCloseReport::default());
    assert_eq!(
        fixture.state(&terminal),
        Some(TerminalRuntimeState::Running)
    );

    fixture.advance_hours(1);
    let report = fixture.pass();
    assert_eq!(
        report,
        IdleTerminalCloseReport {
            closed: vec![IdleTerminalClose {
                terminal: terminal.clone(),
                idle: DAY,
            }],
            deferred: 0,
        }
    );

    // The same release a session close performs: the child is reaped, and the
    // record, the PTY slot, the screen, and the reserved final are all gone.
    assert_eq!(fixture.pty.reaped, vec![terminal.clone()]);
    assert_eq!(fixture.state(&terminal), None);
    assert_eq!(fixture.coordinator.occupied_slots(), 0);
    assert_eq!(
        fixture
            .coordinator
            .retirement_blocker_count_in_workspace(terminal.workspace_id),
        0
    );
    assert_eq!(fixture.coordinator.terminals.retained_screen_cells(), 0);
    assert_eq!(
        fixture.coordinator.retention().lookup(&terminal),
        FinalLookup::Unknown
    );
    assert_eq!(fixture.store.0.last().unwrap().records, Vec::new());
    assert_eq!(fixture.coordinator.last_activity_ms, BTreeMap::new());

    // Nothing is left for a later pass to act on.
    assert_eq!(fixture.pass(), IdleTerminalCloseReport::default());
}

#[test]
fn output_input_and_an_attach_each_restart_the_idle_clock() {
    let mut fixture = Fixture::new();
    let printing = fixture.launch();
    let typed = fixture.launch();
    let opened = fixture.launch();
    let connection = ConnectionId::new();

    fixture.advance_hours(30);
    fixture
        .coordinator
        .output(&printing, b"tick\r\n".to_vec())
        .unwrap();
    let attached = fixture.coordinator.attach(&typed, connection).unwrap();
    let mut writer = Writer::default();
    assert_eq!(
        fixture.coordinator.input(
            &typed,
            InputRequest {
                subscription: attached.subscription,
                connection,
                client: ClientId::new(),
                request: RequestId::new(),
                input_seq: 0,
                operation: None,
            },
            b"ls\r",
            &mut writer,
        ),
        Ok(InputAck::Written)
    );
    fixture
        .coordinator
        .detach(&typed, attached.subscription, connection, &mut writer)
        .unwrap();
    let viewed = fixture
        .coordinator
        .attach_for_client(&opened, connection, ClientId::new(), None, &mut writer)
        .unwrap();
    fixture
        .coordinator
        .detach(&opened, viewed.subscription, connection, &mut writer)
        .unwrap();

    // Thirty hours have passed since launch, but each terminal was used just now.
    assert_eq!(fixture.closed(), Vec::new());
    fixture.advance_hours(23);
    assert_eq!(fixture.closed(), Vec::new());
    fixture.advance_hours(1);
    let mut closed = fixture.closed();
    closed.sort_by_key(|terminal| terminal.terminal_id.as_str());
    let mut expected = vec![printing, typed, opened];
    expected.sort_by_key(|terminal| terminal.terminal_id.as_str());
    assert_eq!(closed, expected);
}

#[test]
fn a_terminal_a_client_is_looking_at_is_never_closed_and_its_open_time_is_not_idle_time() {
    let mut fixture = Fixture::new();
    let terminal = fixture.launch();
    let connection = ConnectionId::new();
    let attached = fixture.coordinator.attach(&terminal, connection).unwrap();

    fixture.advance_hours(100);
    assert_eq!(fixture.closed(), Vec::new());

    // Leaving the pane starts the clock at the last pass that saw it open.
    fixture
        .coordinator
        .detach(
            &terminal,
            attached.subscription,
            connection,
            &mut Writer::default(),
        )
        .unwrap();
    assert_eq!(fixture.closed(), Vec::new());
    fixture.advance_hours(23);
    assert_eq!(fixture.closed(), Vec::new());
    fixture.advance_hours(1);
    assert_eq!(fixture.closed(), vec![terminal]);
}

#[test]
fn a_foreground_job_or_an_unknown_foreground_keeps_the_shell_running() {
    let mut fixture = Fixture::new();
    let busy = fixture.launch();
    let unknown = fixture.launch();
    fixture
        .pty
        .foreground
        .insert(busy.terminal_id.as_str(), Some(false));
    fixture
        .pty
        .foreground
        .insert(unknown.terminal_id.as_str(), None);

    fixture.advance_hours(200);
    assert_eq!(fixture.closed(), Vec::new());
    assert_eq!(fixture.pty.reaped, Vec::new());

    // The job ended without printing anything: the shell is at its prompt and
    // has been silent for the whole time.
    fixture.pty.foreground.remove(&busy.terminal_id.as_str());
    assert_eq!(fixture.closed(), vec![busy]);
    assert_eq!(fixture.state(&unknown), Some(TerminalRuntimeState::Running));
}

#[test]
fn an_adapter_that_cannot_observe_the_foreground_closes_nothing() {
    let mut fixture = Fixture::new();
    // `RetiringSpawner` keeps the port's default answer.
    let mut pty = RetiringSpawner::default();
    let request = request();
    let (terminal, fence) = refs(&request);
    fixture
        .coordinator
        .launch(
            &request,
            terminal.clone(),
            fence,
            Geometry { cols: 80, rows: 24 },
            &mut Resolver,
            &mut fixture.store,
            &mut pty,
        )
        .unwrap();

    fixture.advance_hours(200);
    let report = fixture
        .coordinator
        .close_idle_terminals(DAY, &mut fixture.store, &mut pty);
    assert_eq!(report, IdleTerminalCloseReport::default());
    assert_eq!(pty.0, Vec::new());
    assert_eq!(
        fixture.state(&terminal),
        Some(TerminalRuntimeState::Running)
    );
}

#[test]
fn an_unknown_history_starts_counting_at_the_pass_that_first_sees_it() {
    let mut fixture = Fixture::new();
    let terminal = fixture.launch();
    fixture.advance_hours(200);
    fixture.coordinator.last_activity_ms.clear();

    assert_eq!(fixture.closed(), Vec::new());
    fixture.advance_hours(23);
    assert_eq!(fixture.closed(), Vec::new());
    fixture.advance_hours(1);
    assert_eq!(fixture.closed(), vec![terminal]);
}

#[test]
fn a_child_that_cannot_be_reaped_stays_running_without_holding_back_the_others() {
    let mut fixture = Fixture::new();
    let stuck = fixture.launch();
    let idle = fixture.launch();
    fixture.pty.unreapable.insert(stuck.terminal_id.as_str());

    fixture.advance_hours(24);
    let report = fixture.pass();
    assert_eq!(report.deferred, 1);
    assert_eq!(
        report
            .closed
            .iter()
            .map(|closed| &closed.terminal)
            .collect::<Vec<_>>(),
        vec![&idle]
    );
    assert_eq!(fixture.state(&stuck), Some(TerminalRuntimeState::Running));
    assert_eq!(fixture.coordinator.occupied_slots(), 1);

    // The next pass retries it.
    fixture.pty.unreapable.clear();
    assert_eq!(fixture.closed(), vec![stuck]);
}

#[test]
fn only_running_terminals_are_candidates_and_an_exit_drops_its_clock() {
    let mut fixture = Fixture::new();
    let exited = fixture.launch();
    fixture
        .coordinator
        .exit(&exited, 0, &mut fixture.store)
        .unwrap();
    assert_eq!(fixture.coordinator.last_activity_ms, BTreeMap::new());

    fixture.advance_hours(200);
    assert_eq!(fixture.closed(), Vec::new());
    assert_eq!(fixture.pty.reaped, Vec::new());
    assert_eq!(fixture.state(&exited), Some(TerminalRuntimeState::Exited));
}

#[test]
fn a_failed_save_after_the_close_still_reports_the_terminal_as_closed() {
    let mut fixture = Fixture::new();
    let terminal = fixture.launch();
    fixture.advance_hours(24);

    let report = fixture
        .coordinator
        .close_idle_terminals(DAY, &mut FailingStore, &mut fixture.pty);
    assert_eq!(report.deferred, 0);
    assert_eq!(report.closed.len(), 1);
    assert_eq!(fixture.pty.reaped, vec![terminal.clone()]);
    assert_eq!(fixture.state(&terminal), None);
}
