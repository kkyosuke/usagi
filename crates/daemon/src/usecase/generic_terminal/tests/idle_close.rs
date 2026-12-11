//! 一定時間 idle な generic terminal の自動 close を固定するテスト。時刻は retention の clock を注入する。

use super::*;
use std::sync::{
    Arc,
    atomic::{AtomicI64, Ordering},
};
use usagi_core::domain::{clock::WallClock, id::ConnectionId, terminal_retention::RetentionBudget};

const MINUTE_MS: i64 = 60_000;
const HOUR_MS: i64 = 60 * MINUTE_MS;
const DAY: Duration = Duration::from_hours(24);
/// Minutes between two passes of [`Fixture::steps`], shorter than
/// [`IDLE_PASS_MAX_STEP`] as the daemon's own cadence is.
const STEP_MINUTES: i64 = 10;
/// Passes that count one threshold of idle time.
const DAY_STEPS: usize = 144;

struct FakeClock(Arc<AtomicI64>);

impl WallClock for FakeClock {
    fn now(&self) -> chrono::DateTime<chrono::Utc> {
        chrono::DateTime::from_timestamp_millis(self.0.load(Ordering::SeqCst)).unwrap()
    }
}

/// A PTY whose observations and reap outcome each test scripts per terminal.
#[derive(Default)]
struct IdlePty {
    /// What the PTY reports as its foreground; absent means the shell is at
    /// its prompt.
    foreground: BTreeMap<String, Option<bool>>,
    /// What the PTY reports about other processes; absent means the shell is
    /// alone.
    alone: BTreeMap<String, Option<bool>>,
    unreapable: BTreeSet<String>,
    reaped: Vec<TerminalRef>,
    /// Every termination asked for, whether or not the child could be reaped.
    terminations: usize,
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
        self.terminations += 1;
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

    fn shell_is_alone(&mut self, terminal: &TerminalRef) -> Option<bool> {
        self.alone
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

    fn advance_minutes(&self, minutes: i64) {
        self.now.fetch_add(minutes * MINUTE_MS, Ordering::SeqCst);
    }

    fn launch(&mut self) -> TerminalRef {
        self.launch_in(&request())
    }

    /// Launches one more terminal in the scope `request` names.
    fn launch_in(&mut self, request: &TerminalLaunchRequest) -> TerminalRef {
        let (terminal, fence) = refs(request);
        self.coordinator
            .launch(
                request,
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
            .close_idle_terminals(Some(DAY), &mut self.store, &mut self.pty)
    }

    /// One pass while the automatic close is disabled or its threshold cannot
    /// be read.
    fn pass_without_threshold(&mut self) -> IdleTerminalCloseReport {
        self.coordinator
            .close_idle_terminals(None, &mut self.store, &mut self.pty)
    }

    /// Runs `count` passes [`STEP_MINUTES`] apart and returns what they closed.
    fn steps(&mut self, count: usize) -> Vec<TerminalRef> {
        let mut closed = Vec::new();
        for _ in 0..count {
            self.advance_minutes(STEP_MINUTES);
            let report = self.pass();
            assert_eq!(report.deferred, 0);
            closed.extend(report.closed.into_iter().map(|closed| closed.terminal));
        }
        closed
    }

    fn state(&self, terminal: &TerminalRef) -> Option<TerminalRuntimeState> {
        self.coordinator
            .records()
            .find(|record| record.terminal == *terminal)
            .map(|record| record.state)
    }
}

fn sorted(mut terminals: Vec<TerminalRef>) -> Vec<TerminalRef> {
    terminals.sort_by_key(|terminal| terminal.terminal_id.as_str());
    terminals
}

#[test]
fn a_forgotten_shell_is_closed_once_the_threshold_passes_and_releases_everything() {
    let mut fixture = Fixture::new();
    let terminal = fixture.launch();
    assert_eq!(fixture.coordinator.occupied_slots(), 1);
    assert_ne!(fixture.coordinator.terminals.retained_screen_cells(), 0);

    // The first pass that meets the terminal starts counting at zero.
    assert_eq!(fixture.pass(), IdleTerminalCloseReport::default());
    assert_eq!(fixture.steps(DAY_STEPS - 1), Vec::new());
    assert_eq!(
        fixture.state(&terminal),
        Some(TerminalRuntimeState::Running)
    );

    fixture.advance_minutes(STEP_MINUTES);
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
    // The store is shown the terminal as terminated before it disappears,
    // which is what releases its capacity claim.
    let saves = &fixture.store.0;
    assert_eq!(saves.last().unwrap().records, Vec::new());
    assert_eq!(
        saves[saves.len() - 2]
            .records
            .iter()
            .map(|record| (record.terminal.clone(), record.state))
            .collect::<Vec<_>>(),
        vec![(terminal.clone(), TerminalRuntimeState::Reclaimed)]
    );

    // Nothing is left for a later pass to act on, its idle time included.
    assert_eq!(fixture.pass(), IdleTerminalCloseReport::default());
    assert_eq!(fixture.coordinator.idle_ms, BTreeMap::new());
}

#[test]
fn output_input_and_an_attach_each_restart_the_idle_time_and_a_pass_closes_one_terminal() {
    let mut fixture = Fixture::new();
    let printing = fixture.launch();
    let typed = fixture.launch();
    let opened = fixture.launch();
    let connection = ConnectionId::new();

    assert_eq!(fixture.steps(DAY_STEPS), Vec::new());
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

    // Each terminal was one pass short of the threshold, and was used just now:
    // the next pass starts all three at zero again.
    assert_eq!(fixture.steps(DAY_STEPS), Vec::new());

    // All three reach the threshold in the same pass. Closing waits for the
    // child under the owner's lock, so each pass closes one of them.
    let mut closed = Vec::new();
    for _ in 0..3 {
        let step = fixture.steps(1);
        assert_eq!(step.len(), 1);
        closed.extend(step);
    }
    assert_eq!(sorted(closed), sorted(vec![printing, typed, opened]));
}

#[test]
fn a_terminal_a_client_is_looking_at_is_never_closed_and_its_open_time_is_not_idle_time() {
    let mut fixture = Fixture::new();
    let terminal = fixture.launch();
    let connection = ConnectionId::new();
    let attached = fixture.coordinator.attach(&terminal, connection).unwrap();

    assert_eq!(fixture.steps(5 * DAY_STEPS), Vec::new());

    // Leaving the pane starts the count at the next pass.
    fixture
        .coordinator
        .detach(
            &terminal,
            attached.subscription,
            connection,
            &mut Writer::default(),
        )
        .unwrap();
    assert_eq!(fixture.steps(DAY_STEPS), Vec::new());
    assert_eq!(fixture.steps(1), vec![terminal]);
}

#[test]
fn a_shell_with_a_job_or_an_unknown_observation_keeps_running_and_starts_counting_again() {
    let mut fixture = Fixture::new();
    let foreground_job = fixture.launch();
    let unknown_foreground = fixture.launch();
    let background_job = fixture.launch();
    let unknown_processes = fixture.launch();
    let key = |terminal: &TerminalRef| terminal.terminal_id.as_str();
    fixture
        .pty
        .foreground
        .insert(key(&foreground_job), Some(false));
    fixture
        .pty
        .foreground
        .insert(key(&unknown_foreground), None);
    fixture.pty.alone.insert(key(&background_job), Some(false));
    fixture.pty.alone.insert(key(&unknown_processes), None);

    assert_eq!(fixture.steps(10 * DAY_STEPS), Vec::new());
    assert_eq!(fixture.pty.reaped, Vec::new());

    // Bring every terminal to the pass that finds it busy at the threshold.
    fixture.coordinator.idle_ms.clear();
    assert_eq!(fixture.steps(1 + DAY_STEPS), Vec::new());
    assert_eq!(fixture.coordinator.idle_ms, BTreeMap::new());

    // Both jobs ended without printing anything. A shell that was running
    // something at the threshold was in use: it is not closed by the next pass
    // but once a whole threshold has been counted again.
    fixture.pty.foreground.remove(&key(&foreground_job));
    fixture.pty.alone.remove(&key(&background_job));
    assert_eq!(fixture.steps(DAY_STEPS), Vec::new());
    let closed = [fixture.steps(1), fixture.steps(1)].concat();
    assert_eq!(sorted(closed), sorted(vec![foreground_job, background_job]));
    assert_eq!(fixture.steps(DAY_STEPS), Vec::new());
    assert_eq!(
        fixture.state(&unknown_foreground),
        Some(TerminalRuntimeState::Running)
    );
    assert_eq!(
        fixture.state(&unknown_processes),
        Some(TerminalRuntimeState::Running)
    );
}

#[test]
fn an_adapter_that_cannot_observe_the_shell_closes_nothing() {
    let mut fixture = Fixture::new();
    // `RetiringSpawner` keeps the port's default answers.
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
    assert_eq!(pty.shell_is_foreground(&terminal), None);
    assert_eq!(pty.shell_is_alone(&terminal), None);

    for _ in 0..3 * DAY_STEPS {
        fixture.advance_minutes(STEP_MINUTES);
        let report =
            fixture
                .coordinator
                .close_idle_terminals(Some(DAY), &mut fixture.store, &mut pty);
        assert_eq!(report, IdleTerminalCloseReport::default());
    }
    assert_eq!(pty.0, Vec::new());
    assert_eq!(
        fixture.state(&terminal),
        Some(TerminalRuntimeState::Running)
    );
}

#[test]
fn time_the_daemon_was_not_observing_is_not_idle_time() {
    let mut fixture = Fixture::new();
    let terminal = fixture.launch();

    // The owner existed for a week before the first pass (the automatic close
    // was disabled): that pass starts at zero whatever came before.
    fixture.advance_minutes(7 * 24 * 60);
    assert_eq!(fixture.pass(), IdleTerminalCloseReport::default());

    // The machine slept for a week, or the wall clock jumped ahead. The gap
    // counts as one capped step, not as a week of idle time.
    fixture.advance_minutes(7 * 24 * 60);
    assert_eq!(fixture.pass(), IdleTerminalCloseReport::default());
    let max_step_ms = u64::try_from(IDLE_PASS_MAX_STEP.as_millis()).unwrap();
    assert_eq!(
        fixture.coordinator.idle_ms.values().collect::<Vec<_>>(),
        vec![&max_step_ms]
    );

    // A wall clock that moved backwards counts as no time.
    fixture.advance_minutes(-5 * 60);
    assert_eq!(fixture.pass(), IdleTerminalCloseReport::default());
    assert_eq!(
        fixture.coordinator.idle_ms.values().collect::<Vec<_>>(),
        vec![&max_step_ms]
    );

    // 15 minutes are counted; 23 hours 45 minutes of observed idle time remain.
    assert_eq!(fixture.steps(142), Vec::new());
    fixture.advance_minutes(STEP_MINUTES);
    let report = fixture.pass();
    assert_eq!(
        report.closed,
        vec![IdleTerminalClose {
            terminal,
            idle: DAY + Duration::from_mins(5),
        }]
    );
}

#[test]
fn a_child_that_cannot_be_reaped_stays_running_without_holding_back_the_others() {
    let mut fixture = Fixture::new();
    // Passes visit terminals in id order: the stuck one comes first.
    let launched = sorted(vec![fixture.launch(), fixture.launch()]);
    let (stuck, idle) = (launched[0].clone(), launched[1].clone());
    fixture.pty.unreapable.insert(stuck.terminal_id.as_str());

    assert_eq!(fixture.steps(DAY_STEPS), Vec::new());
    fixture.advance_minutes(STEP_MINUTES);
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

    // Every following pass retries it, without starting its count again.
    fixture.advance_minutes(STEP_MINUTES);
    let report = fixture.pass();
    assert_eq!((report.deferred, report.closed.len()), (1, 0));
    fixture.pty.unreapable.clear();
    assert_eq!(fixture.steps(1), vec![stuck]);
}

#[test]
fn only_running_terminals_are_candidates_and_an_exit_drops_its_idle_time() {
    let mut fixture = Fixture::new();
    let exited = fixture.launch();
    assert_eq!(fixture.steps(2), Vec::new());
    assert_eq!(fixture.coordinator.idle_ms.len(), 1);
    fixture
        .coordinator
        .exit(&exited, 0, &mut fixture.store)
        .unwrap();

    assert_eq!(fixture.steps(2 * DAY_STEPS), Vec::new());
    assert_eq!(fixture.coordinator.idle_ms, BTreeMap::new());
    assert_eq!(fixture.pty.reaped, Vec::new());
    assert_eq!(fixture.state(&exited), Some(TerminalRuntimeState::Exited));
}

#[test]
fn a_close_that_cannot_be_saved_is_reported_once_and_saved_by_a_later_pass() {
    let mut fixture = Fixture::new();
    let terminal = fixture.launch();
    assert_eq!(fixture.steps(DAY_STEPS), Vec::new());
    fixture.advance_minutes(STEP_MINUTES);

    // The shell is gone, so the pass reports it as closed, not as deferred. Its
    // record stays behind in a terminal state that blocks nothing.
    let report =
        fixture
            .coordinator
            .close_idle_terminals(Some(DAY), &mut FailingStore, &mut fixture.pty);
    assert_eq!(report.deferred, 0);
    assert_eq!(report.closed.len(), 1);
    assert_eq!(report.closed[0].terminal, terminal);
    assert_eq!(fixture.pty.reaped, vec![terminal.clone()]);
    assert_eq!(
        fixture.state(&terminal),
        Some(TerminalRuntimeState::Reclaimed)
    );
    assert_eq!(
        fixture
            .coordinator
            .retirement_blocker_count_in_workspace(terminal.workspace_id),
        0
    );

    // While the store keeps failing, a pass neither signals the child again
    // nor reports the terminal again.
    fixture.advance_minutes(STEP_MINUTES);
    let report =
        fixture
            .coordinator
            .close_idle_terminals(Some(DAY), &mut FailingStore, &mut fixture.pty);
    assert_eq!(report, IdleTerminalCloseReport::default());
    assert_eq!(
        fixture.state(&terminal),
        Some(TerminalRuntimeState::Reclaimed)
    );

    // The first pass that can save publishes the terminal state, then forgets
    // the record.
    assert_eq!(fixture.steps(1), Vec::new());
    assert_eq!(fixture.pty.reaped, vec![terminal.clone()]);
    assert_eq!(fixture.state(&terminal), None);
    assert_eq!(fixture.coordinator.occupied_slots(), 0);
    let saves = &fixture.store.0;
    assert_eq!(saves.last().unwrap().records, Vec::new());
    assert_eq!(
        saves[saves.len() - 2].records[0].state,
        TerminalRuntimeState::Reclaimed
    );
    assert_eq!(fixture.coordinator.unsaved_closes, BTreeSet::new());
    assert_eq!(fixture.pass(), IdleTerminalCloseReport::default());
}

#[test]
fn a_pass_without_a_threshold_counts_nothing_and_closes_nothing() {
    let mut fixture = Fixture::new();
    let terminal = fixture.launch();
    assert_eq!(fixture.steps(DAY_STEPS - 1), Vec::new());

    // The terminal is 20 minutes short of its threshold, and stays there
    // however long the automatic close is disabled.
    for _ in 0..DAY_STEPS {
        fixture.advance_minutes(STEP_MINUTES);
        assert_eq!(
            fixture.pass_without_threshold(),
            IdleTerminalCloseReport::default()
        );
    }
    assert_eq!(
        fixture.state(&terminal),
        Some(TerminalRuntimeState::Running)
    );
    assert_eq!(fixture.pty.terminations, 0);

    // Once enabled again, the whole disabled time counts as one capped step
    // of 15 minutes, which still leaves the terminal short of the threshold.
    // A disabled pass that had counted would close it here.
    assert_eq!(fixture.steps(1), Vec::new());
    assert_eq!(fixture.steps(1), vec![terminal]);
}

#[test]
fn a_session_close_that_cannot_be_saved_is_finished_by_a_pass_without_a_threshold() {
    let mut fixture = Fixture::new();
    let terminal = fixture.launch();
    let session = terminal.session_id.unwrap();
    let scope = usagi_core::domain::terminal_launch::TerminalLaunchScope {
        workspace_id: terminal.workspace_id,
        session_id: terminal.session_id,
        worktree_id: terminal.worktree_id,
    };
    assert_eq!(
        fixture
            .coordinator
            .close_session(session, &mut FailingStore, &mut fixture.pty),
        Err(GenericTerminalError::Store)
    );

    // The record that stays behind is not a live terminal to any client: the
    // inventory lists it as not live, it has no final to replay, and it takes
    // neither input nor a slot.
    assert_eq!(
        fixture.state(&terminal),
        Some(TerminalRuntimeState::Reclaimed)
    );
    assert_eq!(
        fixture.coordinator.inventory(&scope),
        vec![TerminalInventoryEntry {
            terminal: terminal.clone(),
            kind: TerminalKind::Terminal,
            live: false,
        }]
    );
    assert_eq!(fixture.coordinator.completed_inventory(&scope), Vec::new());
    assert_eq!(
        fixture.coordinator.ensure_running(&terminal),
        Err(GenericTerminalError::Terminal(RegistryError::Exited))
    );
    assert_eq!(fixture.coordinator.occupied_slots(), 0);

    // A pass that cannot save keeps it for the next one.
    let report =
        fixture
            .coordinator
            .close_idle_terminals(None, &mut FailingStore, &mut fixture.pty);
    assert_eq!(report, IdleTerminalCloseReport::default());
    assert_eq!(
        fixture.state(&terminal),
        Some(TerminalRuntimeState::Reclaimed)
    );

    // The first pass that can save publishes the terminal state and forgets
    // the record, without a threshold and without signalling anything.
    let saves = fixture.store.0.len();
    assert_eq!(
        fixture.pass_without_threshold(),
        IdleTerminalCloseReport::default()
    );
    assert_eq!(fixture.state(&terminal), None);
    assert_eq!(fixture.coordinator.inventory(&scope), Vec::new());
    assert_eq!(fixture.pty.terminations, 1);
    assert_eq!(fixture.pty.reaped, vec![terminal]);
    let saved = &fixture.store.0[saves..];
    assert_eq!(saved.len(), 2);
    assert_eq!(saved[0].records[0].state, TerminalRuntimeState::Reclaimed);
    assert_eq!(saved[1].records, Vec::new());
    assert_eq!(fixture.coordinator.unsaved_closes, BTreeSet::new());

    // Nothing is left to save.
    let saves = fixture.store.0.len();
    assert_eq!(
        fixture.pass_without_threshold(),
        IdleTerminalCloseReport::default()
    );
    assert_eq!(fixture.store.0.len(), saves);
}

#[test]
fn a_close_that_is_saved_leaves_nothing_for_the_retry() {
    let mut fixture = Fixture::new();
    let terminal = fixture.launch();
    assert_eq!(
        fixture.coordinator.close_session(
            terminal.session_id.unwrap(),
            &mut fixture.store,
            &mut fixture.pty
        ),
        Ok(1)
    );
    // No pass has to run to clear it: a draining generation runs none.
    assert_eq!(fixture.coordinator.unsaved_closes, BTreeSet::new());
    assert!(!fixture.coordinator.unsaved_forget);
}

#[test]
fn a_close_that_reaped_only_some_children_forgets_those_and_keeps_the_rest() {
    let mut fixture = Fixture::new();
    let request = request();
    let launched = sorted(vec![
        fixture.launch_in(&request),
        fixture.launch_in(&request),
    ]);
    let (reaped, stuck) = (launched[0].clone(), launched[1].clone());
    fixture.pty.unreapable.insert(stuck.terminal_id.as_str());

    assert_eq!(
        fixture.coordinator.close_session(
            request.scope.session_id.unwrap(),
            &mut fixture.store,
            &mut fixture.pty
        ),
        Err(GenericTerminalError::ReconcileRequired(
            TerminalReconcileState::OrphanRunning
        ))
    );
    assert_eq!(
        fixture.state(&reaped),
        Some(TerminalRuntimeState::Reclaimed)
    );
    assert_eq!(fixture.pty.terminations, 2);

    // The pass forgets the terminal whose child is gone. The one that still
    // runs is left to the close that owns it: the pass does not signal it.
    assert_eq!(
        fixture.pass_without_threshold(),
        IdleTerminalCloseReport::default()
    );
    assert_eq!(fixture.state(&reaped), None);
    assert_eq!(fixture.state(&stuck), Some(TerminalRuntimeState::Running));
    assert_eq!(fixture.pty.terminations, 2);
    assert_eq!(fixture.coordinator.unsaved_closes, BTreeSet::new());
}

#[test]
fn a_close_whose_forgetting_save_fails_is_saved_by_the_next_pass() {
    let mut fixture = Fixture::new();
    let terminal = fixture.launch();
    assert_eq!(fixture.steps(DAY_STEPS), Vec::new());
    fixture.advance_minutes(STEP_MINUTES);

    // The save that publishes the terminal state succeeds; the one that
    // removes the record does not. Memory already forgot the terminal.
    let report =
        fixture
            .coordinator
            .close_idle_terminals(Some(DAY), &mut FailAfter(2), &mut fixture.pty);
    assert_eq!(report.closed.len(), 1);
    assert_eq!(fixture.state(&terminal), None);

    // A pass that cannot save keeps the save for the next one.
    fixture
        .coordinator
        .close_idle_terminals(None, &mut FailingStore, &mut fixture.pty);
    let saves = fixture.store.0.len();
    assert_eq!(
        fixture.pass_without_threshold(),
        IdleTerminalCloseReport::default()
    );
    assert_eq!(fixture.store.0.len(), saves + 1);
    assert_eq!(fixture.store.0.last().unwrap().records, Vec::new());

    // It is saved once.
    fixture.pass_without_threshold();
    assert_eq!(fixture.store.0.len(), saves + 1);
    assert_eq!(fixture.pty.terminations, 1);
}

#[test]
fn a_record_that_left_its_closed_state_is_not_forgotten_by_the_retry() {
    let mut fixture = Fixture::new();
    let terminal = fixture.launch();
    let session = terminal.session_id.unwrap();
    assert_eq!(
        fixture
            .coordinator
            .close_session(session, &mut FailingStore, &mut fixture.pty),
        Err(GenericTerminalError::Store)
    );
    assert_eq!(fixture.coordinator.unsaved_closes.len(), 1);

    // An observation that cannot prove the process is gone fences the record
    // again. It holds a slot and must stay until its owner resolves it.
    fixture
        .coordinator
        .reconcile(&terminal, ProcessObservation::Unknown, &mut fixture.store)
        .unwrap();
    let fenced = TerminalRuntimeState::ReconcileRequired(TerminalReconcileState::IdentityUnknown);
    assert_eq!(fixture.state(&terminal), Some(fenced));

    assert_eq!(
        fixture.pass_without_threshold(),
        IdleTerminalCloseReport::default()
    );
    assert_eq!(fixture.state(&terminal), Some(fenced));
    assert_eq!(fixture.coordinator.occupied_slots(), 1);
    assert_eq!(fixture.pty.terminations, 1);
    // The retry no longer answers for it, whatever its state becomes.
    assert_eq!(fixture.coordinator.unsaved_closes, BTreeSet::new());
    fixture
        .coordinator
        .reconcile(&terminal, ProcessObservation::Gone, &mut fixture.store)
        .unwrap();
    fixture.pass_without_threshold();
    assert_eq!(
        fixture.state(&terminal),
        Some(TerminalRuntimeState::Reclaimed)
    );
}

#[test]
fn close_idle_terminals_excluding_skips_kept_alive_session() {
    let mut fixture = Fixture::new();
    let kept_terminal = fixture.launch();
    let kept_session = kept_terminal.session_id.unwrap();
    let mut other_req = request();
    other_req.scope.session_id = Some(SessionId::new());
    let other_terminal = fixture.launch_in(&other_req);
    let excluded = BTreeSet::from([kept_session]);

    // Step through an entire day of idle passes with kept_session excluded.
    let mut closed = Vec::new();
    for _ in 0..=DAY_STEPS {
        fixture.advance_minutes(STEP_MINUTES);
        let report = fixture.coordinator.close_idle_terminals_excluding(
            Some(DAY),
            &excluded,
            &mut fixture.store,
            &mut fixture.pty,
        );
        closed.extend(report.closed);
    }
    assert_eq!(closed.len(), 1);
    assert_eq!(closed[0].terminal, other_terminal);
    assert_eq!(
        fixture.state(&kept_terminal),
        Some(TerminalRuntimeState::Running)
    );
    assert_eq!(fixture.state(&other_terminal), None);

    // Turning off keep-alive after a long protected stretch must grant a fresh
    // idle window rather than closing the terminal immediately on the next pass.
    fixture.advance_minutes(STEP_MINUTES);
    let after_release = fixture.coordinator.close_idle_terminals_excluding(
        Some(DAY),
        &BTreeSet::new(),
        &mut fixture.store,
        &mut fixture.pty,
    );
    assert_eq!(after_release.closed, Vec::new());
    assert_eq!(
        fixture.state(&kept_terminal),
        Some(TerminalRuntimeState::Running)
    );
    assert_eq!(fixture.coordinator.idle_ms.len(), 1);
}

#[test]
fn keep_alive_resets_idle_time_even_when_an_earlier_terminal_closes_on_the_same_pass() {
    let mut fixture = Fixture::new();
    let first_session = SessionId::new();
    let second_session = SessionId::new();
    let mut first_req = request();
    first_req.scope.session_id = Some(first_session);
    let mut second_req = request();
    second_req.scope.session_id = Some(second_session);

    // Order the two launched terminals by `terminal_id` so the closing terminal
    // is deterministically visited first and triggers the early `break`.
    let launched = sorted(vec![
        fixture.launch_in(&first_req),
        fixture.launch_in(&second_req),
    ]);
    let (closing, kept) = (launched[0].clone(), launched[1].clone());
    let kept_session = kept.session_id.unwrap();

    // Advance both terminals to the threshold boundary without exclusions.
    assert_eq!(fixture.steps(DAY_STEPS), Vec::new());
    assert_eq!(fixture.coordinator.idle_ms.len(), 2);

    // Protect `kept` right before the threshold pass: `closing` closes and
    // breaks the loop, yet `kept` must still be cleared from `idle_ms`.
    fixture.advance_minutes(STEP_MINUTES);
    let report = fixture.coordinator.close_idle_terminals_excluding(
        Some(DAY),
        &BTreeSet::from([kept_session]),
        &mut fixture.store,
        &mut fixture.pty,
    );
    assert_eq!(report.closed.len(), 1);
    assert_eq!(report.closed[0].terminal, closing);
    assert!(
        !fixture
            .coordinator
            .idle_ms
            .contains_key(&kept.terminal_id.as_str())
    );

    // Disabling keep-alive immediately after must grant a fresh idle window.
    fixture.advance_minutes(STEP_MINUTES);
    let after = fixture.coordinator.close_idle_terminals_excluding(
        Some(DAY),
        &BTreeSet::new(),
        &mut fixture.store,
        &mut fixture.pty,
    );
    assert_eq!(after.closed, Vec::new());
    assert_eq!(fixture.state(&kept), Some(TerminalRuntimeState::Running));
}
