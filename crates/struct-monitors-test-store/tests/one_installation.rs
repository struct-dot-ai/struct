//! How the store reads one installation's tables: rows name no owner, the fence is the lease alone,
//! the write guard is a lock per monitor, and the lifecycle is the one a test sets.

use std::future::Future;
use std::pin::pin;
use std::task::{Context, Poll, Waker};

use struct_monitors::model::RowOwner;
use struct_monitors::store::{
    CheckLifecycle, Fence, FenceRefusal, GuardError, MonitorStore, StoreError,
};
use struct_monitors_test_store::{cell, Cell, MemoryStore, Row, Tables};
use struct_ql::Timestamp;

const INSTALLATION: &str = "i1";

/// Run a future that never waits (the in-memory store is always ready).
fn block_on<F: Future>(future: F) -> F::Output {
    let mut future = pin!(future);
    let mut cx = Context::from_waker(Waker::noop());
    for _ in 0..1_000 {
        if let Poll::Ready(value) = future.as_mut().poll(&mut cx) {
            return value;
        }
    }
    panic!("the future never finished");
}

fn t(text: &str) -> Timestamp {
    Timestamp::parse_iso(text).unwrap_or_else(|| panic!("not a time: {text}"))
}

/// A monitor due at 12:00 that failed its last check, leased with `token` until 12:01.
fn monitor(id: &str, token: &str) -> Row {
    vec![
        ("id".into(), Cell::Text(id.into())),
        ("next_eval_at".into(), Cell::Time(t("2026-10-02T12:00:00Z"))),
        ("retry_eval_at".into(), Cell::Null),
        ("cadence_seconds".into(), Cell::Int(300)),
        ("lease_token".into(), Cell::Uuid(token.into())),
        ("lease_until".into(), Cell::Time(t("2026-10-02T12:01:00Z"))),
        ("failed_checks_in_a_row".into(), Cell::Int(1)),
        ("unhealthy_since".into(), Cell::Null),
    ]
}

/// Two leased monitors, the database clock at 12:00:30.
fn store() -> MemoryStore {
    let mut tables = Tables::default();
    tables.rows_mut("monitors").push(monitor("m1", "lease-1"));
    tables.rows_mut("monitors").push(monitor("m2", "lease-2"));
    MemoryStore::new(INSTALLATION, tables, t("2026-10-02T12:00:30Z"))
}

fn fence(monitor_id: &str, token: &str, pipeline: &str) -> Fence {
    Fence {
        monitor_id: monitor_id.into(),
        token: token.into(),
        pipeline: pipeline.into(),
    }
}

fn failed_checks(store: &MemoryStore, monitor_id: &str) -> Option<i64> {
    store
        .dump()
        .rows("monitors")
        .iter()
        .find(|row| cell(row, "id").text() == Some(monitor_id))
        .and_then(|row| cell(row, "failed_checks_in_a_row").int())
}

#[test]
fn a_monitor_read_is_the_installations() {
    let store = store();
    let monitor = block_on(store.get_monitor("m1")).unwrap().unwrap();
    assert_eq!(
        monitor.owner,
        RowOwner::NotStored {
            installation: INSTALLATION.into()
        }
    );
}

#[test]
fn the_fence_is_the_lease_alone() {
    let lost = Err(StoreError::Fenced(FenceRefusal::LeaseLost));
    // A live lease of the check's token writes, whatever pipeline the check names.
    for pipeline in ["evaluator_rust", "evaluator", "draining"] {
        let store = store();
        assert_eq!(
            block_on(store.clear_failed_checks(&fence("m1", "lease-1", pipeline))),
            Ok(())
        );
        assert_eq!(failed_checks(&store, "m1"), Some(0), "{pipeline}");
    }
    // Another token, no row at all, or a lease that ran out: the lease was lost, and nothing is
    // written.
    let store = store();
    let other_token = fence("m1", "lease-2", "evaluator_rust");
    assert_eq!(block_on(store.clear_failed_checks(&other_token)), lost);
    store.edit(|tables| {
        tables
            .rows_mut("monitors")
            .retain(|row| cell(row, "id").text() != Some("m2"));
    });
    let no_row = fence("m2", "lease-2", "evaluator_rust");
    assert_eq!(block_on(store.clear_failed_checks(&no_row)), lost);
    store.set_db_now(t("2026-10-02T12:01:00Z"));
    let ran_out = fence("m1", "lease-1", "evaluator_rust");
    assert_eq!(block_on(store.clear_failed_checks(&ran_out)), lost);
    assert_eq!(failed_checks(&store, "m1"), Some(1));
}

#[test]
fn the_write_guard_is_a_lock_per_monitor() {
    let store = store();
    let held = block_on(store.write_guard("m1", "evaluator_rust")).unwrap();
    // Busy for its monitor until released, under any pipeline name; free for another monitor.
    assert_eq!(
        block_on(store.write_guard("m1", "draining")),
        Err(GuardError::Busy)
    );
    let other = block_on(store.write_guard("m2", "draining")).unwrap();
    block_on(store.release_write_guard(held));
    let again = block_on(store.write_guard("m1", "evaluator")).unwrap();
    block_on(store.release_write_guard(again));
    block_on(store.release_write_guard(other));
}

#[test]
fn the_lifecycle_is_the_one_set_and_a_read_fails_once_when_told() {
    let store = store();
    assert_eq!(
        block_on(store.check_lifecycle()),
        Ok(CheckLifecycle::Active)
    );
    for lifecycle in [
        CheckLifecycle::Paused,
        CheckLifecycle::Unavailable,
        CheckLifecycle::Active,
    ] {
        store.set_lifecycle(lifecycle);
        assert_eq!(block_on(store.check_lifecycle()), Ok(lifecycle));
    }
    store.fail_next("check_lifecycle");
    assert_eq!(
        block_on(store.check_lifecycle()),
        Err(StoreError::Database(
            "injected failure of check_lifecycle".into()
        ))
    );
    assert_eq!(
        block_on(store.check_lifecycle()),
        Ok(CheckLifecycle::Active)
    );
}
