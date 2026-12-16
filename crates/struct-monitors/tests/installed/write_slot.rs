//! Record host slots, sleeps and store calls in one journal to verify when each write attempt
//! acquires and releases its slot.

mod support;

use std::future::Future;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};

use struct_monitors::check_runner::{CheckConfig, CheckRunner};
use struct_monitors::monitor_activities::CheckFailure;
use struct_monitors::store::MonitorStore;
use struct_monitors_test_store::Cell;
use support::interleave::Interleaved;
use support::*;

const DUE: &str = "2026-10-02T12:00:00Z";

fn world(value: f64) -> (World, Journal) {
    let world = World::new(
        MonitorSpec::default(),
        DUE,
        vec![Answer::Value(Some(value))],
    );
    let journal: Journal = Arc::new(Mutex::new(Vec::new()));
    world.host.journal_into(&journal);
    (world, journal)
}

/// Run one check through a journaling store; the hand-over is noted too.
fn check(
    world: &World,
    journal: &Journal,
    store: &Interleaved<'_, struct_monitors_test_store::MemoryStore>,
) -> Result<struct_monitors::CheckOutcome, CheckFailure> {
    let noted = Arc::clone(journal);
    let hand_over = move |_: &str, _: &[String]| noted.lock().unwrap().push("hand_over".into());
    world.check_on(store, plus(t(DUE), 150), &hand_over)
}

fn entries(journal: &Journal) -> Vec<String> {
    journal.lock().unwrap().clone()
}

/// From the second lifecycle read (the last `check_lifecycle` read, after the query) on.
fn from_the_second_lifecycle_read(journal: &[String]) -> Vec<String> {
    let at = journal
        .iter()
        .rposition(|e| e == "check_lifecycle")
        .unwrap();
    journal[at..].to_vec()
}

fn count(journal: &[String], entry: &str) -> usize {
    journal.iter().filter(|e| *e == entry).count()
}

#[test]
fn the_slot_begins_after_the_query_and_ends_after_the_guard_and_the_last_write_back() {
    let (world, journal) = world(25.0);
    let store = Interleaved::new(&world.store).with_journal(Arc::clone(&journal));
    let outcome = check(&world, &journal, &store).unwrap();
    assert_eq!(outcome.outcome, "completed");
    let all = entries(&journal);
    assert_eq!(count(&all, "write_slot begins"), 1);
    assert_eq!(count(&all, "write_slot ends"), 1);
    let tail = from_the_second_lifecycle_read(&all);
    // The lifecycle read again, then `async with policy.write_slot()` around
    // `_write_evaluation`: the guard, the re-read, the writers, `policy.finish` (the last write-back)
    // and the guard's commit; the hand-over comes after the slot.
    assert_eq!(
        tail[..4],
        [
            "check_lifecycle",
            "write_slot begins",
            "write_guard",
            "get_monitor"
        ]
    );
    assert_eq!(
        tail[tail.len() - 4..],
        [
            "finish_check",
            "release_write_guard",
            "write_slot ends",
            "hand_over"
        ]
    );
    assert!(tail.contains(&"create_firing_with_monitor_state".to_string()));
    // Nothing before the slot wrote: the query's reads and the lifecycle reads only.
    let before = &all[..all.iter().position(|e| e == "write_slot begins").unwrap()];
    assert_eq!(
        before,
        [
            "check_lifecycle",
            "get_monitor",
            "encoding_version",
            "encoding_version",
            "check_lifecycle"
        ]
    );
}

#[test]
fn a_busy_write_guard_ends_its_try_and_the_retry_waits_outside_the_slot() {
    let (world, journal) = world(25.0);
    world.store.fail_next("write_guard");
    let store = Interleaved::new(&world.store).with_journal(Arc::clone(&journal));
    let outcome = check(&world, &journal, &store).unwrap();
    assert_eq!(outcome.outcome, "completed");
    let tail = from_the_second_lifecycle_read(&entries(&journal));
    // `except MonitorGroupingBusy: retry_busy_write()`: outside the `async with`, so the slot (and the
    // lease's `writing` mark) ends before the 0.25 s wait and is taken again for the next try.
    assert_eq!(
        tail[..8],
        [
            "check_lifecycle",
            "write_slot begins",
            "write_guard",
            "write_slot ends",
            "sleep 0.25",
            "write_slot begins",
            "write_guard",
            "get_monitor"
        ]
    );
    assert_eq!(
        tail[tail.len() - 4..],
        [
            "finish_check",
            "release_write_guard",
            "write_slot ends",
            "hand_over"
        ]
    );
}

#[test]
fn a_guard_busy_for_the_whole_budget_ends_every_try_and_releases_the_lease_outside_them() {
    let (world, journal) = world(25.0);
    let held = block_on(world.store.write_guard("m1", PIPELINE)).expect("another session's guard");
    let store = Interleaved::new(&world.store).with_journal(Arc::clone(&journal));
    let outcome = check(&world, &journal, &store).unwrap();
    assert_eq!(outcome.outcome, "dropped");
    let tail = from_the_second_lifecycle_read(&entries(&journal));
    // 20 s of 0.25 s waits from the first try: 81 tries, each its own slot, then the release.
    let tries = ["write_slot begins", "write_guard", "write_slot ends"];
    let mut expected = vec!["check_lifecycle".to_string()];
    for n in 0..81 {
        if n > 0 {
            expected.push("sleep 0.25".into());
        }
        expected.extend(tries.iter().map(|e| e.to_string()));
    }
    expected.push("release".into());
    assert_eq!(tail, expected);
    assert_eq!(world.lines("monitor_evaluator.write_guard_busy").len(), 1);
    block_on(world.store.release_write_guard(held));
}

#[test]
fn the_write_back_budget_counts_from_the_first_slot_not_from_the_wait_for_one() {
    let (world, journal) = world(25.0);
    // The first try waits 30 s for a place (`async with self._write_slot`) before it begins;
    // `_write_started` is read inside the slot, so the 20 s budget starts after that wait.
    world.host.slot_waits.lock().unwrap().push(30.0);
    let held = block_on(world.store.write_guard("m1", PIPELINE)).expect("another session's guard");
    let store = Interleaved::new(&world.store).with_journal(Arc::clone(&journal));
    let outcome = check(&world, &journal, &store).unwrap();
    assert_eq!(outcome.outcome, "dropped");
    assert_eq!(count(&entries(&journal), "sleep 0.25"), 80);
    block_on(world.store.release_write_guard(held));
}

#[test]
fn an_error_inside_the_write_phase_ends_the_slot_after_the_guard_is_rolled_back() {
    let (world, journal) = world(3.0);
    world.store.fail_next("update_monitor_metadata_only");
    let store = Interleaved::new(&world.store).with_journal(Arc::clone(&journal));
    let failed = check(&world, &journal, &store).unwrap_err();
    assert!(matches!(failed, CheckFailure::Store(_)), "{failed:?}");
    let tail = from_the_second_lifecycle_read(&entries(&journal));
    // The exception leaves `_write_evaluation` through the guard's `async with` (rolled back), then
    // the slot's: nothing after it, no write-back and no hand-over.
    assert_eq!(
        tail[tail.len() - 3..],
        [
            "update_monitor_metadata_only",
            "abandon_write_guard",
            "write_slot ends"
        ]
    );
    assert_eq!(count(&tail, "write_slot begins"), 1);
}

#[test]
fn a_fence_refusal_inside_the_write_phase_ends_the_slot_after_the_guard_is_rolled_back() {
    let (world, journal) = world(25.0);
    // Another replica takes the lease over once the check asks for its guard.
    let store = Interleaved::new(&world.store)
        .with_journal(Arc::clone(&journal))
        .before(
            "write_guard",
            Box::pin(async {
                world.store.edit(|tables| {
                    struct_monitors_test_store::set(
                        &mut tables.rows_mut("monitors")[0],
                        "lease_token",
                        Cell::Uuid("00000000-0000-4000-8000-00000000beef".into()),
                    );
                });
            }),
        );
    let outcome = check(&world, &journal, &store).unwrap();
    assert_eq!(
        (outcome.outcome.as_str(), outcome.refusal.as_deref()),
        ("refused", Some("lease_lost"))
    );
    let tail = from_the_second_lifecycle_read(&entries(&journal));
    assert_eq!(
        tail[tail.len() - 3..],
        [
            "create_firing_with_monitor_state",
            "abandon_write_guard",
            "write_slot ends"
        ]
    );
}

#[test]
fn a_check_dropped_inside_its_write_phase_ends_the_slot() {
    let (world, journal) = world(25.0);
    // The last write-back never answers: the check stays inside its write phase until the evaluator
    // drops its future (its cap or a lost lease), releasing the slot even on cancellation.
    let store = Interleaved::new(&world.store)
        .with_journal(Arc::clone(&journal))
        .before("finish_check", Box::pin(std::future::pending()));
    world.store.set_db_now(plus(t(DUE), 150));
    world.host.set(plus(t(DUE), 150));
    let claimed = world.claim();
    let bound = world.bound();
    let runner = CheckRunner {
        store: &store,
        reader: &world.reader,
        host: &bound,
        signals: &world.signals,
        parser: Arc::new(trees()),
        caches: &world.caches,
        config: CheckConfig::default(),
    };
    let alive = || true;
    let hand_over = |_: &str, _: &[String]| {};
    let mut running = Box::pin(runner.run(INSTALLATION, &claimed, &alive, None, None, &hand_over));
    let mut cx = Context::from_waker(Waker::noop());
    assert!(matches!(running.as_mut().poll(&mut cx), Poll::Pending));
    let inside = entries(&journal);
    assert_eq!(inside.last().map(String::as_str), Some("finish_check"));
    assert_eq!(
        (
            count(&inside, "write_slot begins"),
            count(&inside, "write_slot ends")
        ),
        (1, 0)
    );
    drop(running);
    assert_eq!(
        entries(&journal).last().map(String::as_str),
        Some("write_slot ends")
    );
}
