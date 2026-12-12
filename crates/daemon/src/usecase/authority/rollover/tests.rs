use std::error::Error as _;
use std::sync::Arc;
use std::sync::mpsc::channel;

use usagi_core::domain::id::DaemonGeneration;

use super::*;
use crate::usecase::authority::admission::{AdmissionGate, RequestClass, ResourceOwner};
use crate::usecase::authority::fixture::{
    MemoryLocator, MemoryRegistryFile, build, hello, operation, process, registry,
};
use crate::usecase::authority::registry::{
    GenerationEntry, HandoffPhase, RegistryError, RegistrySnapshot,
};
use crate::usecase::authority::workers::{ClientWorkers, ConnectionShutdown};
use crate::usecase::authority::{routing::RolloverRefusal, routing::RoutingLedger};

const STEPS: [HandoffStep; 10] = [
    HandoffStep::BeforeIntent,
    HandoffStep::AfterIntent,
    HandoffStep::BeforeBarrier,
    HandoffStep::AfterBarrier,
    HandoffStep::BeforeRegistryCommit,
    HandoffStep::AfterRegistryCommit,
    HandoffStep::BeforeLocatorPublish,
    HandoffStep::AfterLocatorPublish,
    HandoffStep::BeforeComplete,
    HandoffStep::AfterComplete,
];

struct World {
    store: GenerationRegistry,
    file: Arc<MemoryRegistryFile>,
    locator: MemoryLocator,
    gate: AdmissionGate,
    old: DaemonGeneration,
    next: DaemonGeneration,
}

impl World {
    fn document(&self) -> RegistrySnapshot {
        self.store.load().unwrap()
    }

    fn old_locator(&self) -> PublishedLocator {
        PublishedLocator {
            generation: self.old,
            endpoint: "generations/old/sock".into(),
        }
    }

    fn next_locator(&self) -> PublishedLocator {
        PublishedLocator {
            generation: self.next,
            endpoint: "generations/next/sock".into(),
        }
    }
}

fn world() -> World {
    let (store, file) = registry(2);
    let old = DaemonGeneration::new();
    let next = DaemonGeneration::new();
    store
        .update(|document| {
            document.generations.push(GenerationEntry {
                generation: old,
                role: GenerationRole::Active,
                endpoint: "generations/old/sock".into(),
                process: process(1),
                expected_build: build("old"),
                verified_build: None,
                revision: 1,
            });
            document.current = Some(old);
            Ok(())
        })
        .unwrap();
    store
        .update(|document| {
            document.register_standby(2, next, "generations/next/sock", process(2), build("next"))
        })
        .unwrap();
    store
        .update(|document| document.verify_standby_build(next, &build("next")))
        .unwrap();
    let locator = MemoryLocator::naming(PublishedLocator {
        generation: old,
        endpoint: "generations/old/sock".into(),
    });
    let gate = AdmissionGate::new(old, GenerationRole::Active);
    World {
        store,
        file,
        locator,
        gate,
        old,
        next,
    }
}

fn both_alive(process: &ProcessIdentity) -> ProcessObservation {
    ProcessObservation::VerifiedAlive(process.clone())
}

fn none_alive(_: &ProcessIdentity) -> ProcessObservation {
    ProcessObservation::Gone
}

#[test]
fn a_rollover_publishes_the_successor_only_after_the_registry_commit() {
    let world = world();
    let op = operation("a");
    let mut observed_at_publish = None;

    let outcome = execute_rollover_with(
        &world.store,
        &world.locator,
        Some(&world.gate),
        &op,
        Some(world.old),
        world.next,
        &mut |step| {
            if step == HandoffStep::BeforeLocatorPublish {
                observed_at_publish = Some(world.store.load().unwrap().to_document());
            }
            Ok(())
        },
    )
    .unwrap();

    assert_eq!(outcome, RolloverOutcome::Advanced);
    // The registry already named the successor before the locator moved, so a
    // client that follows the locator can only ever land on a committed
    // authority.
    let at_publish = observed_at_publish.unwrap();
    assert_eq!(at_publish.current, Some(world.next));
    assert_eq!(at_publish.handoff.unwrap().phase, HandoffPhase::Committed);

    assert_eq!(world.locator.publishes(), vec![world.next_locator()]);
    let document = world.document();
    assert_eq!(document.document().current, Some(world.next));
    assert_eq!(
        document.document().role(world.old),
        Some(GenerationRole::Draining)
    );
    assert!(document.document().handoff.is_none());
    assert_eq!(document.document().completed_operation, Some(op));
    assert_eq!(world.gate.role(), GenerationRole::Draining);
    // The old generation can no longer spawn, but still serves its terminals.
    assert_eq!(
        world
            .gate
            .admit(RequestClass::Spawn, ResourceOwner::Unscoped)
            .unwrap_err()
            .to_string(),
        "generation does not hold control authority"
    );
    assert!(
        world
            .gate
            .admit(RequestClass::TerminalIo, ResourceOwner::SelfGeneration)
            .unwrap()
            .is_some()
    );
}

#[test]
fn the_first_activation_needs_no_predecessor_and_no_barrier() {
    let (store, _) = registry(2);
    let locator = MemoryLocator::default();
    let generation = DaemonGeneration::new();
    store
        .update(|document| {
            document.register_standby(
                2,
                generation,
                "generations/first/sock",
                process(7),
                build("next"),
            )
        })
        .unwrap();
    store
        .update(|document| document.verify_standby_build(generation, &build("next")))
        .unwrap();

    let op = operation("first");
    execute_rollover(&store, &locator, None, &op, None, generation).unwrap();
    assert_eq!(store.load().unwrap().document().current, Some(generation));
    assert_eq!(
        locator.publishes(),
        vec![PublishedLocator {
            generation,
            endpoint: "generations/first/sock".into(),
        }]
    );
}

#[test]
fn a_crash_at_any_boundary_recovers_to_exactly_one_authority() {
    for step in STEPS {
        let world = world();
        let op = operation("a");
        let crashed = execute_rollover_with(
            &world.store,
            &world.locator,
            Some(&world.gate),
            &op,
            Some(world.old),
            world.next,
            &mut |reached| {
                if reached == step {
                    Err(io::Error::other("process killed"))
                } else {
                    Ok(())
                }
            },
        );
        assert!(crashed.is_err(), "{step:?}");

        // A fresh process reconciles both durable objects.
        let outcome = recover(&world.store, &world.locator, &mut both_alive).unwrap();
        let document = world.document();
        let document = document.document();
        document.validate(2).unwrap();
        assert!(document.handoff.is_none(), "{step:?}");

        let committed = matches!(
            step,
            HandoffStep::AfterRegistryCommit
                | HandoffStep::BeforeLocatorPublish
                | HandoffStep::AfterLocatorPublish
                | HandoffStep::BeforeComplete
                | HandoffStep::AfterComplete
        );
        let (expected_current, expected_locator) = if committed {
            (world.next, world.next_locator())
        } else {
            (world.old, world.old_locator())
        };
        assert_eq!(document.current, Some(expected_current), "{step:?}");
        assert_eq!(
            world.locator.read().unwrap(),
            LocatorObservation::Published(expected_locator),
            "{step:?}"
        );
        match (step, &outcome) {
            (HandoffStep::BeforeIntent | HandoffStep::AfterComplete, outcome) => {
                assert_eq!(*outcome, RecoveryOutcome::Consistent, "{step:?}");
            }
            (_, outcome) if committed => {
                assert_eq!(*outcome, RecoveryOutcome::RolledForward(op), "{step:?}");
            }
            (_, outcome) => assert_eq!(*outcome, RecoveryOutcome::AbortedIntent(op), "{step:?}"),
        }

        // Recovery is idempotent: replaying it changes nothing.
        assert_eq!(
            recover(&world.store, &world.locator, &mut both_alive).unwrap(),
            RecoveryOutcome::Consistent,
            "{step:?}"
        );
    }
}

#[test]
fn a_crash_that_takes_both_processes_converges_on_no_authority() {
    for step in STEPS {
        let world = world();
        let op = operation("a");
        let _ = execute_rollover_with(
            &world.store,
            &world.locator,
            Some(&world.gate),
            &op,
            Some(world.old),
            world.next,
            &mut |reached| {
                if reached == step {
                    Err(io::Error::other("process killed"))
                } else {
                    Ok(())
                }
            },
        );

        let outcome = recover(&world.store, &world.locator, &mut none_alive).unwrap();
        assert!(
            matches!(outcome, RecoveryOutcome::FailedClosed(_)),
            "{step:?}: {outcome:?}"
        );
        let document = world.document();
        let document = document.document();
        document.validate(2).unwrap();
        assert_eq!(document.current, None, "{step:?}");
        assert_eq!(document.retained(), 0, "{step:?}");
        assert_eq!(
            world.locator.read().unwrap(),
            LocatorObservation::Absent,
            "{step:?}"
        );
    }
}

#[test]
fn a_failed_registry_commit_reopens_the_barrier_and_keeps_the_old_authority() {
    let world = world();
    let op = operation("a");
    let failure = execute_rollover_with(
        &world.store,
        &world.locator,
        Some(&world.gate),
        &op,
        Some(world.old),
        world.next,
        &mut |step| {
            if step == HandoffStep::BeforeRegistryCommit {
                Err(io::Error::other("registry unavailable"))
            } else {
                Ok(())
            }
        },
    )
    .unwrap_err();
    assert!(failure.to_string().contains("registry unavailable"));

    // Nothing outside this process saw the barrier, so control work resumes.
    assert_eq!(world.gate.role(), GenerationRole::Active);
    assert!(
        world
            .gate
            .admit(RequestClass::Spawn, ResourceOwner::Unscoped)
            .unwrap()
            .is_some()
    );
    assert_eq!(world.document().document().current, Some(world.old));
    assert_eq!(
        world.locator.read().unwrap(),
        LocatorObservation::Published(world.old_locator())
    );

    // The same operation can be retried and completes.
    execute_rollover(
        &world.store,
        &world.locator,
        Some(&world.gate),
        &op,
        Some(world.old),
        world.next,
    )
    .unwrap();
    assert_eq!(world.document().document().current, Some(world.next));
}

#[test]
fn the_process_local_guard_runs_after_control_drains_and_before_any_write() {
    let world = world();
    let operation = operation("guarded");
    let successor = hello(world.next, &build("next"));
    let ledger = RoutingLedger::new();
    let revision = world.document().document().revision;
    let plan = RolloverPlan {
        ledger: &ledger,
        successor: &successor,
        planned_revision: revision,
        from: Some(world.old),
        to: world.next,
    };
    let writes = world.file.writes();
    let contents = world.file.contents();
    let mut observed_barrier = false;

    let failure = execute_gated_rollover_with_guard(
        &world.store,
        &world.locator,
        &world.gate,
        &plan,
        &operation,
        &mut || {
            observed_barrier = true;
            assert_eq!(world.gate.role(), GenerationRole::Draining);
            assert!(!world.gate.is_open(LeaseClass::ActiveControl));
            assert_eq!(world.gate.outstanding(LeaseClass::ActiveControl), 0);
            Err(RolloverRefusal::McpAuthorityRetained {
                credentials: 1,
                restart_requested: false,
            })
        },
    )
    .unwrap_err();

    assert!(observed_barrier);
    assert!(matches!(
        failure,
        HandoffFailure::Routing(RolloverRefusal::McpAuthorityRetained {
            credentials: 1,
            restart_requested: false,
        })
    ));
    assert_eq!(world.file.writes(), writes);
    assert_eq!(world.file.contents(), contents);
    assert_eq!(world.document().document().current, Some(world.old));
    assert_eq!(
        world.locator.read().unwrap(),
        LocatorObservation::Published(world.old_locator())
    );
    assert_eq!(world.gate.role(), GenerationRole::Active);
    assert!(world.gate.is_open(LeaseClass::ActiveControl));
}

#[test]
fn a_guarded_lost_ack_replay_reopens_its_temporary_barrier() {
    let world = world();
    let operation = operation("guarded-replay");
    let successor = hello(world.next, &build("next"));
    let ledger = RoutingLedger::new();
    let plan = RolloverPlan {
        ledger: &ledger,
        successor: &successor,
        planned_revision: world.document().document().revision,
        from: Some(world.old),
        to: world.next,
    };
    execute_gated_rollover_with_guard(
        &world.store,
        &world.locator,
        &world.gate,
        &plan,
        &operation,
        &mut || Ok(()),
    )
    .unwrap();
    let writes = world.file.writes();
    let replay_gate = AdmissionGate::new(world.old, GenerationRole::Active);
    let replay_plan = RolloverPlan {
        ledger: &ledger,
        successor: &successor,
        planned_revision: world.document().document().revision,
        from: Some(world.old),
        to: world.next,
    };
    let mut guard_calls = 0;

    assert_eq!(
        execute_gated_rollover_with_guard(
            &world.store,
            &world.locator,
            &replay_gate,
            &replay_plan,
            &operation,
            &mut || {
                guard_calls += 1;
                Ok(())
            },
        )
        .unwrap(),
        RolloverOutcome::AlreadyCompleted
    );
    assert_eq!(
        guard_calls, 0,
        "a completed replay must not run its effectful guard"
    );
    assert_eq!(world.file.writes(), writes);
    assert_eq!(replay_gate.role(), GenerationRole::Active);
    assert!(replay_gate.is_open(LeaseClass::ActiveControl));
}

#[test]
fn a_guarded_committed_replay_is_effect_free_before_locator_recovery() {
    let world = world();
    let operation = operation("guarded-committed-replay");
    let successor = hello(world.next, &build("next"));
    let ledger = RoutingLedger::new();
    let plan = RolloverPlan {
        ledger: &ledger,
        successor: &successor,
        planned_revision: world.document().document().revision,
        from: Some(world.old),
        to: world.next,
    };
    world.locator.fail_publish(true);
    assert!(matches!(
        execute_gated_rollover_with_guard(
            &world.store,
            &world.locator,
            &world.gate,
            &plan,
            &operation,
            &mut || Ok(()),
        ),
        Err(HandoffFailure::Locator(_))
    ));
    let replay_gate = AdmissionGate::new(world.old, GenerationRole::Active);
    let replay_plan = RolloverPlan {
        ledger: &ledger,
        successor: &successor,
        planned_revision: world.document().document().revision,
        from: Some(world.old),
        to: world.next,
    };
    let mut guard_calls = 0;

    assert_eq!(
        execute_gated_rollover_with_guard(
            &world.store,
            &world.locator,
            &replay_gate,
            &replay_plan,
            &operation,
            &mut || {
                guard_calls += 1;
                Ok(())
            },
        )
        .unwrap(),
        RolloverOutcome::AlreadyCompleted
    );
    assert_eq!(guard_calls, 0);
    assert_eq!(replay_gate.role(), GenerationRole::Active);
    assert!(replay_gate.is_open(LeaseClass::ActiveControl));
}

#[test]
fn a_guarded_replay_completed_during_the_guard_confirms_draining_without_split_brain() {
    let world = world();
    let operation = operation("guarded-concurrent-replay");
    let successor = hello(world.next, &build("next"));
    let ledger = RoutingLedger::new();
    let plan = RolloverPlan {
        ledger: &ledger,
        successor: &successor,
        planned_revision: world.document().document().revision,
        from: Some(world.old),
        to: world.next,
    };
    let mut guard_calls = 0;

    assert_eq!(
        execute_gated_rollover_with_guard(
            &world.store,
            &world.locator,
            &world.gate,
            &plan,
            &operation,
            &mut || {
                guard_calls += 1;
                execute_rollover(
                    &world.store,
                    &world.locator,
                    None,
                    &operation,
                    Some(world.old),
                    world.next,
                )
                .map(|_| ())
                .map_err(|_| RolloverRefusal::McpAuthorityUnavailable)
            },
        )
        .unwrap(),
        RolloverOutcome::AlreadyCompleted
    );
    assert_eq!(guard_calls, 1);
    // `world.next` already took durable Active authority during `guard`, so
    // `world.old`'s barrier must stay durably Draining rather than reopening Active.
    assert_eq!(world.gate.role(), GenerationRole::Draining);
    assert!(world.gate.is_durably_draining());
    assert!(!world.gate.is_open(LeaseClass::ActiveControl));
    assert_eq!(world.document().document().current, Some(world.next));
}

#[test]
fn a_failed_locator_publish_leaves_a_committed_handoff_that_rolls_forward() {
    let world = world();
    let op = operation("a");
    world.locator.fail_publish(true);
    let failure = execute_rollover(
        &world.store,
        &world.locator,
        Some(&world.gate),
        &op,
        Some(world.old),
        world.next,
    )
    .unwrap_err();
    assert!(failure.to_string().contains("current locator failed"));
    assert!(failure.source().is_none());

    // The commit is durable, so the old authority is never restored.
    assert_eq!(world.document().document().current, Some(world.next));
    assert_eq!(world.gate.role(), GenerationRole::Draining);
    assert_eq!(
        world.gate.abort_draining().unwrap_err().to_string(),
        "generation does not hold control authority"
    );

    world.locator.fail_publish(false);
    assert_eq!(
        recover(&world.store, &world.locator, &mut both_alive).unwrap(),
        RecoveryOutcome::RolledForward(op)
    );
    assert_eq!(world.locator.publishes(), vec![world.next_locator()]);
}

#[test]
fn a_lost_ack_replays_into_the_same_result_without_a_second_effect() {
    let world = world();
    let op = operation("a");
    execute_rollover(
        &world.store,
        &world.locator,
        Some(&world.gate),
        &op,
        Some(world.old),
        world.next,
    )
    .unwrap();
    let writes = world.file.writes();

    // The client never saw the reply and retries the same operation.
    assert_eq!(
        execute_rollover(
            &world.store,
            &world.locator,
            Some(&world.gate),
            &op,
            Some(world.old),
            world.next,
        )
        .unwrap(),
        RolloverOutcome::AlreadyCompleted
    );
    assert_eq!(world.file.writes(), writes);
    assert_eq!(world.locator.publishes().len(), 1);
    assert_eq!(world.document().document().retained(), 2);
}

#[test]
fn a_concurrent_rollover_for_a_different_operation_is_refused() {
    let world = world();
    let first = operation("a");
    let second = operation("b");
    execute_rollover_with(
        &world.store,
        &world.locator,
        Some(&world.gate),
        &first,
        Some(world.old),
        world.next,
        &mut |step| {
            if step == HandoffStep::AfterIntent {
                Err(io::Error::other("process paused"))
            } else {
                Ok(())
            }
        },
    )
    .unwrap_err();

    let failure = execute_rollover(
        &world.store,
        &world.locator,
        Some(&world.gate),
        &second,
        Some(world.old),
        world.next,
    )
    .unwrap_err();
    assert!(matches!(
        &failure,
        HandoffFailure::Registry(registry)
            if registry.refusal() == Some(RegistryError::HandoffInProgress)
    ));
    assert_eq!(world.document().document().current, Some(world.old));
    // The generation limit still holds: no third process was admitted.
    assert_eq!(world.document().document().retained(), 2);
}

#[test]
fn the_handoff_waits_for_an_effect_that_is_already_running() {
    let world = Arc::new(world());
    let op = operation("a");
    let lease = world
        .gate
        .admit(RequestClass::Spawn, ResourceOwner::Unscoped)
        .unwrap()
        .unwrap();
    let (committed, observe_commit) = channel();

    let handoff = {
        let world = Arc::clone(&world);
        std::thread::spawn(move || {
            let outcome = execute_rollover(
                &world.store,
                &world.locator,
                Some(&world.gate),
                &op,
                Some(world.old),
                world.next,
            )
            .unwrap();
            committed.send(()).unwrap();
            outcome
        })
    };

    // While the spawn holds its lease the authority cannot move.
    assert_eq!(
        observe_commit.try_recv(),
        Err(std::sync::mpsc::TryRecvError::Empty)
    );
    assert_eq!(world.document().document().current, Some(world.old));
    lease.revalidate().unwrap();
    drop(lease);

    assert_eq!(handoff.join().unwrap(), RolloverOutcome::Advanced);
    observe_commit.recv().unwrap();
    assert_eq!(world.document().document().current, Some(world.next));
}

struct FakeRolloverConnection(std::sync::Mutex<Option<std::sync::mpsc::Sender<()>>>);

impl ConnectionShutdown for FakeRolloverConnection {
    fn shutdown(&self) -> io::Result<()> {
        drop(self.0.lock().unwrap().take());
        Ok(())
    }
}

#[test]
fn collection_joins_every_client_worker_before_recording_retirement() {
    let world = world();
    let op = operation("a");
    execute_rollover(
        &world.store,
        &world.locator,
        Some(&world.gate),
        &op,
        Some(world.old),
        world.next,
    )
    .unwrap();

    let workers = ClientWorkers::new();
    let (sender, receiver) = channel();
    let joined = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let handle = {
        let joined = Arc::clone(&joined);
        std::thread::spawn(move || {
            assert!(receiver.recv().is_err());
            joined.store(true, std::sync::atomic::Ordering::Release);
        })
    };
    workers.register(
        Box::new(FakeRolloverConnection(std::sync::Mutex::new(Some(sender)))),
        handle,
    );

    // The draining owner keeps serving its terminals until the last owned
    // operation finishes; collection waits on that barrier before retiring.
    let owned = world.gate.acquire(LeaseClass::OwnerTerminal).unwrap();
    assert_eq!(world.gate.outstanding(LeaseClass::OwnerTerminal), 1);
    drop(owned);
    let barrier = collect_retired(&world.store, &world.gate, &workers, world.old).unwrap();

    assert!(barrier.is_clean());
    assert_eq!(barrier.joined, 1);
    assert!(joined.load(std::sync::atomic::Ordering::Acquire));
    assert_eq!(world.gate.role(), GenerationRole::Retired);
    assert_eq!(
        world.document().document().role(world.old),
        Some(GenerationRole::Retired)
    );
    // The freed slot lets a further generation be admitted.
    assert_eq!(world.document().document().retained(), 1);
}

#[test]
fn recovery_surfaces_a_durable_failure_instead_of_guessing() {
    let world = world();
    world.locator.fail_read(true);
    assert!(matches!(
        recover(&world.store, &world.locator, &mut both_alive),
        Err(HandoffFailure::Locator(_))
    ));

    world.locator.fail_read(false);
    world.locator.fail_retire(true);
    assert!(matches!(
        recover(&world.store, &world.locator, &mut none_alive),
        Err(HandoffFailure::Locator(_))
    ));
    // Nothing was committed, so the next attempt sees the same state.
    assert_eq!(world.document().document().current, Some(world.old));

    world.locator.fail_retire(false);
    world.file.fail_read(true);
    assert!(matches!(
        recover(&world.store, &world.locator, &mut both_alive),
        Err(HandoffFailure::Registry(_))
    ));
    world.file.fail_read(false);

    // A locator that has to be republished, but cannot be.
    world.locator.retire().unwrap();
    world.locator.fail_publish(true);
    assert!(matches!(
        recover(&world.store, &world.locator, &mut both_alive),
        Err(HandoffFailure::Locator(_))
    ));

    // The repair is written to the locator before the registry, so a registry
    // failure leaves the plan replayable rather than half applied.
    world.locator.fail_publish(false);
    world.file.fail_write(true);
    assert!(matches!(
        recover(&world.store, &world.locator, &mut none_alive),
        Err(HandoffFailure::Registry(_))
    ));
    world.file.fail_write(false);
    assert_eq!(world.document().document().current, Some(world.old));
}

#[test]
fn an_unreadable_locator_is_replaced_by_the_live_active_endpoint() {
    let world = world();
    world.locator.make_unreadable();
    assert_eq!(
        recover(&world.store, &world.locator, &mut both_alive).unwrap(),
        RecoveryOutcome::RepairedCurrent
    );
    assert_eq!(world.locator.publishes(), vec![world.old_locator()]);
    assert_eq!(world.document().document().current, Some(world.old));
}

#[test]
fn a_rollover_onto_an_unknown_successor_is_refused_before_any_write() {
    let world = world();
    let op = operation("a");
    let failure = execute_rollover(
        &world.store,
        &world.locator,
        Some(&world.gate),
        &op,
        Some(world.old),
        DaemonGeneration::new(),
    )
    .unwrap_err();
    assert!(matches!(
        &failure,
        HandoffFailure::Registry(registry)
            if registry.refusal() == Some(RegistryError::UnknownGeneration)
    ));
    assert_eq!(world.gate.role(), GenerationRole::Active);
    assert_eq!(
        world.locator.publishes(),
        [] as [crate::usecase::authority::handoff::PublishedLocator; 0]
    );
}

#[test]
fn a_gated_rollover_hands_authority_over_when_every_participant_can_route_by_owner() {
    let world = world();
    let ledger = RoutingLedger::new();
    let successor = crate::usecase::authority::fixture::hello(world.next, &build("next"));
    let plan = RolloverPlan {
        ledger: &ledger,
        successor: &successor,
        planned_revision: world.document().document().revision,
        from: Some(world.old),
        to: world.next,
    };
    let outcome = execute_gated_rollover_with_guard(
        &world.store,
        &world.locator,
        &world.gate,
        &plan,
        &operation("a"),
        &mut || Ok(()),
    )
    .unwrap();
    assert_eq!(outcome, RolloverOutcome::Advanced);
    assert_eq!(world.document().document().current, Some(world.next));
}

#[test]
fn a_participant_that_cannot_route_by_owner_stops_the_rollover_before_any_write() {
    let world = world();
    let before = world.file.contents();
    let writes = world.file.writes();
    let ledger = RoutingLedger::new();
    ledger.admit(
        usagi_core::domain::id::ConnectionId::new(),
        &legacy_client_hello(),
    );
    let successor = crate::usecase::authority::fixture::hello(world.next, &build("next"));
    let plan = RolloverPlan {
        ledger: &ledger,
        successor: &successor,
        planned_revision: world.document().document().revision,
        from: Some(world.old),
        to: world.next,
    };
    let failure = execute_gated_rollover_with_guard(
        &world.store,
        &world.locator,
        &world.gate,
        &plan,
        &operation("a"),
        &mut || Ok(()),
    )
    .unwrap_err();

    assert!(matches!(
        failure,
        HandoffFailure::Routing(RolloverRefusal::ClientRoutingUnsupported { connections: 1 })
    ));
    // Nothing observable moved: the old generation still admits control work,
    // the locator still names it, and the registry was not rewritten.
    assert_eq!(world.gate.role(), GenerationRole::Active);
    assert_eq!(
        world.locator.publishes(),
        [] as [crate::usecase::authority::handoff::PublishedLocator; 0]
    );
    assert_eq!(world.file.contents(), before);
    assert_eq!(world.file.writes(), writes);
}

/// A client from a build that predates owner-generation routing.
fn legacy_client_hello() -> usagi_core::infrastructure::ipc::ClientHello {
    usagi_core::infrastructure::ipc::ClientHello {
        client_id: usagi_core::infrastructure::ipc::ClientId("legacy".into()),
        surface: None,
        connection_nonce: "nonce".into(),
        expected_daemon_generation: None,
        supported_protocols: Vec::new(),
        capabilities: Vec::new(),
        required_capabilities: Vec::new(),
        build: build("old"),
        workspace: None,
        client_auth: None,
    }
}

#[test]
fn failures_are_reported_by_their_source_rather_than_flattened() {
    let admission: HandoffFailure =
        crate::usecase::authority::admission::AdmissionRefusal::Retired.into();
    assert_eq!(admission.to_string(), "generation is retired");
    let registry: HandoffFailure = RegistryError::Corrupt.into();
    assert_eq!(registry.to_string(), RegistryError::Corrupt.to_string());
    let locator: HandoffFailure = io::Error::other("unlink").into();
    assert!(locator.to_string().contains("unlink"));
    let routing: HandoffFailure = RolloverRefusal::SuccessorRoutingUnsupported.into();
    assert_eq!(
        routing.to_string(),
        RolloverRefusal::SuccessorRoutingUnsupported.to_string()
    );
    assert_eq!(format!("{:?}", HandoffStep::BeforeIntent), "BeforeIntent");
}

#[test]
fn gated_rollover_confirms_barrier_and_handles_in_progress_and_w1_w2_races() {
    // 1. After a gated rollover succeeds, the gate must be durably confirmed
    //    (not left barred so abort_draining cannot reopen it).
    let world1 = world();
    let ledger = RoutingLedger::new();
    let successor = hello(world1.next, &build("next"));
    let plan = RolloverPlan {
        ledger: &ledger,
        successor: &successor,
        planned_revision: world1.document().document().revision,
        from: Some(world1.old),
        to: world1.next,
    };
    let op = operation("confirm-test");
    execute_gated_rollover_with_guard(
        &world1.store,
        &world1.locator,
        &world1.gate,
        &plan,
        &op,
        &mut || Ok(()),
    )
    .unwrap();
    assert!(world1.gate.is_durably_draining());
    assert!(world1.gate.abort_draining().is_err());

    // 2. A Preparing handoff for the SAME operation is NOT AlreadyCompleted
    //    (kills `&&` -> `||` on `handoff.operation == *operation && handoff.phase == Committed`).
    let world2 = world();
    let ledger2 = RoutingLedger::new();
    let successor2 = hello(world2.next, &build("next"));
    let op2 = operation("in-progress-op");
    world2
        .store
        .update(|doc| begin_handoff(doc, &op2, Some(world2.old), world2.next))
        .unwrap();
    let plan2 = RolloverPlan {
        ledger: &ledger2,
        successor: &successor2,
        planned_revision: world2.document().document().revision,
        from: Some(world2.old),
        to: world2.next,
    };
    let mut guard_ran = false;
    let outcome = execute_gated_rollover_with_guard(
        &world2.store,
        &world2.locator,
        &world2.gate,
        &plan2,
        &op2,
        &mut || {
            guard_ran = true;
            Ok(())
        },
    )
    .unwrap();
    assert!(guard_ran);
    assert_eq!(outcome, RolloverOutcome::Advanced);
    assert_eq!(world2.document().document().current, Some(world2.next));

    // 3. A Committed handoff for a DIFFERENT operation is NOT AlreadyCompleted.
    let world3 = world();
    let ledger3 = RoutingLedger::new();
    let successor3 = hello(world3.next, &build("next"));
    let first_op = operation("first-committed");
    world3
        .store
        .update(|doc| {
            begin_handoff(doc, &first_op, Some(world3.old), world3.next)?;
            commit_registry(doc, &first_op)
        })
        .unwrap();
    let plan3 = RolloverPlan {
        ledger: &ledger3,
        successor: &successor3,
        planned_revision: world3.document().document().revision,
        from: Some(world3.old),
        to: world3.next,
    };
    let err = execute_gated_rollover_with_guard(
        &world3.store,
        &world3.locator,
        &world3.gate,
        &plan3,
        &operation("other-op"),
        &mut || Ok(()),
    )
    .unwrap_err();
    assert!(matches!(err, HandoffFailure::Registry(_)));
    assert_eq!(world3.gate.role(), GenerationRole::Active);
}

#[test]
fn rollover_recovery_between_w1_and_w2_settles_barrier_without_publishing() {
    // 4. If recovery aborts W1 (leaving `old` Active) before W2 runs, neither
    //    `execute_rollover_with` nor `execute_gated_rollover_with_guard`
    //    publishes the standby locator or strands `old` in Draining.
    let world4 = world();
    let op4 = operation("aborted-between-w1-w2");
    let outcome = execute_rollover_with(
        &world4.store,
        &world4.locator,
        Some(&world4.gate),
        &op4,
        Some(world4.old),
        world4.next,
        &mut |step| {
            if step == HandoffStep::BeforeRegistryCommit {
                recover(&world4.store, &world4.locator, &mut both_alive).unwrap();
            }
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(outcome, RolloverOutcome::AlreadyCompleted);
    assert_eq!(world4.gate.role(), GenerationRole::Active);
    assert_eq!(world4.locator.publishes(), vec![]);

    // 5. If recovery fails closed (retiring `old`) between W1 and W2, the gate
    //    stays durably Draining (never reopens Active) and does not publish `next`.
    let world5 = world();
    let op5 = operation("failed-closed-between-w1-w2");
    let outcome = execute_rollover_with(
        &world5.store,
        &world5.locator,
        Some(&world5.gate),
        &op5,
        Some(world5.old),
        world5.next,
        &mut |step| {
            if step == HandoffStep::BeforeRegistryCommit {
                recover(&world5.store, &world5.locator, &mut none_alive).unwrap();
            }
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(outcome, RolloverOutcome::AlreadyCompleted);
    assert!(world5.gate.is_durably_draining());
    assert_eq!(world5.locator.publishes(), vec![]);

    // 6. Calling without a local gate (e.g., external orchestrator) also returns
    //    AlreadyCompleted cleanly without publishing when W1 is aborted before W2.
    let world6 = world();
    let op6 = operation("aborted-without-gate");
    let outcome = execute_rollover_with(
        &world6.store,
        &world6.locator,
        None,
        &op6,
        Some(world6.old),
        world6.next,
        &mut |step| {
            if step == HandoffStep::BeforeRegistryCommit {
                recover(&world6.store, &world6.locator, &mut both_alive).unwrap();
            }
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(outcome, RolloverOutcome::AlreadyCompleted);
    assert_eq!(world6.locator.publishes(), vec![]);
}

#[test]
fn gated_rollover_settles_barrier_on_concurrent_completion_and_w1_abort() {
    struct AbortBeforeW2 {
        inner: Arc<MemoryRegistryFile>,
        writes: std::sync::atomic::AtomicUsize,
        op: OperationId,
    }
    impl crate::usecase::authority::registry::RegistryFile for AbortBeforeW2 {
        fn read(&self) -> io::Result<Option<String>> {
            self.inner.read()
        }
        fn compare_and_write(&self, expected: Option<&str>, contents: &str) -> io::Result<bool> {
            let ok = self.inner.compare_and_write(expected, contents)?;
            if ok
                && self
                    .writes
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                    == 0
            {
                let raw = self.inner.read()?.unwrap();
                let mut doc: super::super::registry::RegistryDocument =
                    serde_json::from_str(&raw).unwrap();
                crate::usecase::authority::handoff::abort_handoff(&mut doc, &self.op).unwrap();
                doc.revision += 1;
                let updated = serde_json::to_string(&doc).unwrap();
                assert!(self.inner.compare_and_write(Some(&raw), &updated)?);
            }
            Ok(ok)
        }
    }

    // 6. Gated rollover where another caller completes the op while `guard` runs:
    //    `begin_handoff` returns AlreadyCompleted and `barrier` is confirmed.
    let world6 = world();
    let ledger6 = RoutingLedger::new();
    let successor6 = hello(world6.next, &build("next"));
    let op6 = operation("raced-in-guard");
    let plan6 = RolloverPlan {
        ledger: &ledger6,
        successor: &successor6,
        planned_revision: world6.document().document().revision,
        from: Some(world6.old),
        to: world6.next,
    };
    let outcome = execute_gated_rollover_with_guard(
        &world6.store,
        &world6.locator,
        &world6.gate,
        &plan6,
        &op6,
        &mut || {
            world6
                .store
                .update(|doc| {
                    begin_handoff(doc, &op6, Some(world6.old), world6.next)?;
                    commit_registry(doc, &op6)?;
                    complete_handoff(doc, &op6)
                })
                .unwrap();
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(outcome, RolloverOutcome::AlreadyCompleted);
    assert!(world6.gate.is_durably_draining());

    // 7. Gated rollover where `commit_registry` returns AlreadyCompleted after
    //    W1 was concurrently aborted (restoring `old` Active).
    let world8 = world();
    let op8 = operation("abort-after-w1-gated");
    let wrapped = GenerationRegistry::new(
        AbortBeforeW2 {
            inner: Arc::clone(&world8.file),
            writes: std::sync::atomic::AtomicUsize::new(0),
            op: op8.clone(),
        },
        2,
    );
    let ledger8 = RoutingLedger::new();
    let successor8 = hello(world8.next, &build("next"));
    let plan8 = RolloverPlan {
        ledger: &ledger8,
        successor: &successor8,
        planned_revision: wrapped.load().unwrap().document().revision,
        from: Some(world8.old),
        to: world8.next,
    };
    let outcome = execute_gated_rollover_with_guard(
        &wrapped,
        &world8.locator,
        &world8.gate,
        &plan8,
        &op8,
        &mut || Ok(()),
    )
    .unwrap();
    assert_eq!(outcome, RolloverOutcome::AlreadyCompleted);
    assert_eq!(world8.gate.role(), GenerationRole::Active);
    assert_eq!(world8.locator.publishes(), vec![]);
}

#[test]
fn guard_refusal_reopens_gate_before_releasing_routing_freeze() {
    let world = world();
    let ledger = RoutingLedger::new();
    let successor = hello(world.next, &build("next"));
    let plan = RolloverPlan {
        ledger: &ledger,
        successor: &successor,
        planned_revision: world.document().document().revision,
        from: Some(world.old),
        to: world.next,
    };
    let op = operation("guard-refusal-drop-order");

    let observed_role = std::thread::scope(|scope| {
        let (entered_tx, entered_rx) = channel();
        let mut waiter = None;
        let failure = execute_gated_rollover_with_guard(
            &world.store,
            &world.locator,
            &world.gate,
            &plan,
            &op,
            &mut || {
                // `routing_freeze` is held while `guard` runs and `gate` is in
                // pre-commit Draining. Spawn a thread that blocks in
                // `ledger.admit` and reads `gate.role()` the instant it unblocks.
                assert_eq!(world.gate.role(), GenerationRole::Draining);
                let gate = &world.gate;
                let ledger_ref = &ledger;
                let entered_tx = entered_tx.clone();
                waiter = Some(scope.spawn(move || {
                    entered_tx.send(()).unwrap();
                    ledger_ref.admit(
                        usagi_core::domain::id::ConnectionId::new(),
                        &legacy_client_hello(),
                    );
                    gate.role()
                }));
                entered_rx.recv().unwrap();
                std::thread::sleep(std::time::Duration::from_millis(10));
                Err(RolloverRefusal::McpAuthorityUnavailable)
            },
        )
        .unwrap_err();
        assert!(matches!(
            failure,
            HandoffFailure::Routing(RolloverRefusal::McpAuthorityUnavailable)
        ));
        waiter.unwrap().join().unwrap()
    });
    assert_eq!(observed_role, GenerationRole::Active);
}
