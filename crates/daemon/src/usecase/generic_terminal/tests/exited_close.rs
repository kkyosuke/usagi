//! exit の保存に失敗した generic terminal を close したとき、capacity claim を正規の経路で解放することを固定するテスト。

use super::*;
use crate::usecase::generation::GenerationRole;
use crate::usecase::resources::allocator::{
    AllocatorDocument, ClaimState, ResourceAllocator, ResourceKind,
};
use crate::usecase::resources::durable::{ShardedRuntimeState, ShardedTerminalStore};
use crate::usecase::resources::fixture::{
    FakeLogicalClock, MemoryArchive, MemoryFile, ObservedChildren, SharedBytes, policy,
};
use crate::usecase::resources::shard::{ResourceState, ShardDocument};

/// One running generic terminal on the sharded store, with a single pool slot.
struct Fixture {
    owner: DaemonGeneration,
    allocator: SharedBytes,
    archive: MemoryArchive,
    coordinator: GenericTerminalCoordinator,
    spawner: RetiringSpawner,
    request: TerminalLaunchRequest,
    terminal: TerminalRef,
}

impl Fixture {
    fn launched() -> (Self, ShardedTerminalStore) {
        let owner = DaemonGeneration::new();
        let request = request();
        let (mut terminal, mut fence) = refs(&request);
        terminal.daemon_generation = owner;
        fence.owner_daemon_generation = owner;
        let mut fixture = Self {
            owner,
            allocator: SharedBytes::default(),
            archive: MemoryArchive::new(),
            coordinator: GenericTerminalCoordinator::new(1, 64, 1),
            spawner: RetiringSpawner::default(),
            request,
            terminal: terminal.clone(),
        };
        let mut store = fixture.store(ObservedChildren::new().with(7, "start"));
        fixture
            .coordinator
            .launch(
                &fixture.request,
                terminal,
                fence,
                Geometry { cols: 80, rows: 24 },
                &mut Resolver,
                &mut store,
                &mut fixture.spawner,
            )
            .unwrap();
        (fixture, store)
    }

    /// This generation's store, with what the process can prove about children.
    fn store(&self, children: ObservedChildren) -> ShardedTerminalStore {
        ShardedTerminalStore::new(
            ShardedRuntimeState::new(
                self.owner,
                GenerationRole::Active,
                ResourceAllocator::new(MemoryFile::new(&self.allocator), policy(1, 1)),
                Box::new(self.archive.clone()),
                Box::new(children),
                Box::new(FakeLogicalClock::at(10)),
            )
            .unwrap(),
        )
    }

    /// The child exits, and the save that would record it fails.
    fn exit_without_saving(&mut self) {
        assert_eq!(
            self.coordinator.exit(&self.terminal, 0, &mut FailingStore),
            Err(GenericTerminalError::ReconcileRequired(
                TerminalReconcileState::PersistAfterExit
            ))
        );
    }

    fn close(&mut self, store: &mut ShardedTerminalStore) -> usize {
        self.coordinator
            .close_session(
                self.request.scope.session_id.unwrap(),
                store,
                &mut self.spawner,
            )
            .unwrap()
    }

    fn claim(&self) -> ClaimState {
        let document: AllocatorDocument =
            serde_json::from_str(&self.allocator.get().unwrap()).unwrap();
        assert_eq!(
            document.pool_used(ResourceKind::Terminal),
            usize::from(document.claim(&self.terminal).unwrap().state != ClaimState::Released)
        );
        document.claim(&self.terminal).unwrap().state
    }

    fn shard_state(&self) -> Option<ResourceState> {
        let document: ShardDocument =
            serde_json::from_str(&self.archive.bytes(self.owner).get().unwrap()).unwrap();
        document.resource(&self.terminal).map(|entry| entry.state)
    }
}

/// This process observed the exit, so the child is provably gone: the close
/// publishes the terminal state and the claim is released through the outbox,
/// within the same daemon lifetime and without signalling anything.
#[test]
fn closing_a_terminal_whose_exit_was_not_saved_releases_its_claim() {
    let (mut fixture, mut store) = Fixture::launched();
    fixture.exit_without_saving();
    assert_eq!(fixture.claim(), ClaimState::Live);

    assert_eq!(fixture.close(&mut store), 1);

    assert_eq!(fixture.claim(), ClaimState::Released);
    assert_eq!(fixture.shard_state(), None);
    // The child was already reaped by the exit this process observed.
    assert_eq!(fixture.spawner.0, Vec::new());
    assert_eq!(fixture.coordinator.snapshot().records, Vec::new());
}

/// A later save may already have recorded the unsaved exit as an unprovable
/// record. The shard then keeps it fenced — the record's own state is no proof —
/// until the OS proves the recorded child gone.
#[test]
fn an_exit_already_saved_as_unprovable_is_released_only_by_an_os_proof() {
    let (mut fixture, mut store) = Fixture::launched();
    fixture.exit_without_saving();
    // Any successful save writes the reconcile-required state through.
    store.save(fixture.coordinator.snapshot()).unwrap();
    assert_eq!(fixture.shard_state(), Some(ResourceState::OwnershipUnknown));

    assert_eq!(fixture.close(&mut store), 1);
    assert_eq!(fixture.coordinator.snapshot().records, Vec::new());
    assert_eq!(fixture.shard_state(), Some(ResourceState::OwnershipUnknown));
    assert_eq!(fixture.claim(), ClaimState::Live);

    // The next save by a process that can prove the child gone resolves it.
    let mut proving = fixture.store(ObservedChildren::new().with_gone(7));
    proving.save(fixture.coordinator.snapshot()).unwrap();
    assert_eq!(fixture.claim(), ClaimState::Released);
}

/// A close whose publishing save fails keeps the terminal record, and the retry
/// converges without the exit having to be observed a second time.
#[test]
fn a_failed_close_of_an_unsaved_exit_converges_on_retry() {
    let (mut fixture, mut store) = Fixture::launched();
    fixture.exit_without_saving();

    assert_eq!(
        fixture.coordinator.close_session(
            fixture.request.scope.session_id.unwrap(),
            &mut FailingStore,
            &mut fixture.spawner,
        ),
        Err(GenericTerminalError::Store)
    );
    assert_eq!(
        fixture.coordinator.snapshot().records[0].state,
        TerminalRuntimeState::Reclaimed
    );

    assert_eq!(fixture.close(&mut store), 1);
    assert_eq!(fixture.claim(), ClaimState::Released);
}

/// The same failed close is also finished by the cleanup pass, as a close that
/// reaped its child is: the record is registered for the retry even though
/// nothing was signalled for it.
#[test]
fn a_failed_close_of_an_unsaved_exit_is_finished_by_the_cleanup_pass() {
    let (mut fixture, mut store) = Fixture::launched();
    fixture.exit_without_saving();
    assert_eq!(
        fixture.coordinator.close_session(
            fixture.request.scope.session_id.unwrap(),
            &mut FailingStore,
            &mut fixture.spawner,
        ),
        Err(GenericTerminalError::Store)
    );
    assert_eq!(fixture.claim(), ClaimState::Live);

    let report = fixture
        .coordinator
        .close_idle_terminals(None, &mut store, &mut fixture.spawner);

    assert_eq!(report, IdleTerminalCloseReport::default());
    assert_eq!(fixture.coordinator.snapshot().records, Vec::new());
    assert_eq!(fixture.claim(), ClaimState::Released);
    assert_eq!(fixture.shard_state(), None);
    assert_eq!(fixture.spawner.0, Vec::new());
}

#[test]
fn exit_was_observed_requires_both_persist_after_exit_state_and_registry_exit() {
    // 1. A record in PersistAfterExit without an observed registry exit must
    // NOT publish Reclaimed or release its capacity claim without OS proof.
    let (mut fixture, mut store) = Fixture::launched();
    fixture
        .coordinator
        .record_mut(&fixture.terminal)
        .unwrap()
        .state = TerminalRuntimeState::ReconcileRequired(TerminalReconcileState::PersistAfterExit);

    assert_eq!(fixture.close(&mut store), 1);
    assert_eq!(fixture.claim(), ClaimState::Live);
    assert_eq!(fixture.shard_state(), Some(ResourceState::OwnershipUnknown));

    // 2. An already-persisted Exited record with an observed registry exit is
    // not treated as an unsaved exit: if the forget save fails, it stays Exited
    // and is not queued into `unsaved_closes`.
    let (mut fixture, mut store) = Fixture::launched();
    fixture
        .coordinator
        .exit(&fixture.terminal, 0, &mut store)
        .unwrap();
    assert_eq!(
        fixture.coordinator.close_session(
            fixture.request.scope.session_id.unwrap(),
            &mut FailingStore,
            &mut fixture.spawner,
        ),
        Err(GenericTerminalError::Store)
    );
    assert!(fixture.coordinator.unsaved_closes.is_empty());
    assert_eq!(
        fixture.coordinator.snapshot().records[0].state,
        TerminalRuntimeState::Exited
    );
}

#[test]
fn finish_unsaved_closes_only_finishes_records_queued_in_unsaved_closes() {
    let (mut fixture, _) = Fixture::launched();
    fixture.exit_without_saving();
    assert_eq!(
        fixture.coordinator.close_session(
            fixture.request.scope.session_id.unwrap(),
            &mut FailingStore,
            &mut fixture.spawner,
        ),
        Err(GenericTerminalError::Store)
    );

    // Insert an unrelated `Reclaimed` record that is NOT in `unsaved_closes`.
    // Retrying the queued unsaved close must forget only the queued terminal.
    let mut unrelated = fixture.coordinator.snapshot().records[0].clone();
    unrelated.terminal.terminal_id = usagi_core::domain::id::TerminalId::new();
    unrelated.state = TerminalRuntimeState::Reclaimed;
    let unrelated_key = unrelated.terminal.terminal_id.as_str();
    fixture
        .coordinator
        .records
        .insert(unrelated_key.clone(), unrelated);

    let mut store = Store::default();
    let report = fixture
        .coordinator
        .close_idle_terminals(None, &mut store, &mut fixture.spawner);
    assert_eq!(report, IdleTerminalCloseReport::default());
    assert!(
        !fixture
            .coordinator
            .records
            .contains_key(&fixture.terminal.terminal_id.as_str())
    );
    assert!(fixture.coordinator.records.contains_key(&unrelated_key));

    // When neither `unsaved_closes` nor `unsaved_forget` is pending, the retry
    // pass must not issue a redundant persist.
    let mut idle_store = Store::default();
    let report =
        fixture
            .coordinator
            .close_idle_terminals(None, &mut idle_store, &mut fixture.spawner);
    assert_eq!(report, IdleTerminalCloseReport::default());
    assert_eq!(idle_store.0.len(), 0);
}
