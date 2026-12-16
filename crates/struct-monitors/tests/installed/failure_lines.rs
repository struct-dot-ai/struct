//! A failed rollup catalog read allows evaluation to continue. A failed lifecycle read
//! skips the check with `lifecycle_unavailable`. Verify the warning and the exception
//! text recorded by `Signals::log_exception` as `exception.message`.

mod support;

use std::future::{ready, Future};
use std::sync::Mutex;

use struct_monitors::caches::Caches;
use struct_monitors::check_runner::CheckConfig;
use struct_monitors::monitor_activities::{run_monitor_check, CheckRunKind, EvaluatorPolicy};
use struct_monitors::monitor_conditions::condition_catalog;
use struct_monitors::monitor_evaluation_service::{EvaluationService, Lifecycle};
use struct_monitors::monitor_write_scope::CheckWrites;
use struct_monitors::reader::{ReadAnswer, ReadErrorClass, ReadFailure, Reader};
use struct_monitors::signals::{exception, Recorded, EXCEPTION_CHARS};
use struct_monitors::store::Fence;
use struct_monitors::Installed;
use struct_ql::{ReadRequest, TextParser};
use support::texts::{CATALOG_PRESSURE, CATALOG_WARNING, LIFECYCLE_FAILED};
use support::*;

/// Fails every read with `failure`, counting them.
struct Failing {
    failure: ReadFailure,
    reads: Mutex<usize>,
}

impl Reader for Failing {
    fn read(
        &self,
        _request: &ReadRequest,
        _budget: f64,
    ) -> impl Future<Output = ReadAnswer> + Send {
        *self.reads.lock().unwrap() += 1;
        ready(ReadAnswer::Failed(self.failure.clone()))
    }
}

fn catalog_read_failing_with(message: &str, type_name: &str, class: ReadErrorClass) -> Recorded {
    let reader = Failing {
        failure: ReadFailure {
            sent: true,
            message: message.into(),
            type_name: type_name.into(),
            class,
        },
        reads: Mutex::new(0),
    };
    let host = TestHost::new(t("2026-12-06T09:17:00Z"));
    let bound = Installed::new(&host, struct_ql::scope::ReadScope::single("struct"));
    let caches = Caches::new();
    let signals = Recorded::default();
    let catalog = block_on(condition_catalog(
        &reader,
        &bound,
        &signals,
        &caches,
        INSTALLATION,
    ))
    .unwrap();
    assert!(catalog.is_empty());
    // The first read's failure ends the catalog read.
    assert_eq!(*reader.reads.lock().unwrap(), 1);
    signals
}

#[test]
fn a_failed_catalog_read_names_its_failure_under_pythons_warning() {
    let timeout = "Network Error: Connection timeout to host https://clickhouse.example:8443/?database=default&readonly=1";
    let signals = catalog_read_failing_with(timeout, "OperationalError", ReadErrorClass::Network);
    assert_eq!(
        signals.lines_starting("Could not read"),
        vec![CATALOG_WARNING]
    );
    assert_eq!(
        *signals.exceptions.lock().unwrap(),
        vec![(
            CATALOG_WARNING.to_string(),
            format!("OperationalError: {timeout}")
        )]
    );
}

/// The PostgreSQL store's error text already leads with its driver class
/// (`struct-monitors-postgres`' `errors::describe`): it is named once, as is a text that doesn't.
#[test]
fn an_exception_names_its_class_once() {
    for (class, text, named) in [
        (
            "ProgrammingError",
            "ProgrammingError (42703): column \"evaluation_revision\" does not exist",
            "ProgrammingError (42703): column \"evaluation_revision\" does not exist",
        ),
        (
            "TimeoutError",
            "TimeoutError: pool timed out while waiting for an open connection",
            "TimeoutError: pool timed out while waiting for an open connection",
        ),
        (
            "OperationalError",
            "injected failure of check_lifecycle",
            "OperationalError: injected failure of check_lifecycle",
        ),
        (
            "OperationalError",
            "Network Error: Connection timeout to host https://clickhouse.example:8443/",
            "OperationalError: Network Error: Connection timeout to host https://clickhouse.example:8443/",
        ),
        (
            "DatabaseError",
            "DatabaseErrors are named once",
            "DatabaseError: DatabaseErrors are named once",
        ),
    ] {
        assert_eq!(exception(class, text), named);
    }
}

#[test]
fn a_long_failure_is_cut_to_a_thousand_characters() {
    let body = format!(
        "Received ClickHouse exception, code: 241, server response: Code: 241. DB::Exception: (total) memory \
         limit exceeded: {} (for url https://clickhouse.example:8443)",
        "é".repeat(3000)
    );
    let signals =
        catalog_read_failing_with(&body, "DatabaseError", ReadErrorClass::Server { code: 241 });
    let exceptions = signals.exceptions.lock().unwrap();
    assert_eq!(exceptions.len(), 1);
    let (line, exception) = &exceptions[0];
    assert_eq!(line, CATALOG_WARNING);
    assert_eq!(exception.chars().count(), EXCEPTION_CHARS);
    assert!(exception.starts_with(
        "DatabaseError: Received ClickHouse exception, code: 241, server response: Code: 241. DB::Exception: \
         (total) memory limit exceeded: éé"
    ));
}

/// A capacity refusal is logged without an exception and leaves no cache entry.
#[test]
fn a_capacity_refusal_of_the_catalog_names_no_exception() {
    let refused = "Received ClickHouse exception, code: 202, server response: Code: 202. DB::Exception: Too many \
                   simultaneous queries for user telemetry_monitor. (TOO_MANY_SIMULTANEOUS_QUERIES)";
    let signals = catalog_read_failing_with(
        refused,
        "DatabaseError",
        ReadErrorClass::Server { code: 202 },
    );
    assert_eq!(
        signals.lines_starting("ClickHouse refused"),
        vec![CATALOG_PRESSURE]
    );
    assert!(signals.exceptions.lock().unwrap().is_empty());
}

/// `run_monitor_check`'s first lifecycle read.
#[test]
fn a_lifecycle_read_that_fails_names_the_stores_error() {
    let world = World::new(
        MonitorSpec::default(),
        "2026-10-02T12:00:00Z",
        vec![Answer::Value(Some(25.0))],
    );
    let claimed = world.claim();
    world.store.fail_next("check_lifecycle");
    let bound = world.bound();
    let mut svc = EvaluationService {
        store: &world.store,
        reader: &world.reader,
        host: &bound,
        signals: &world.signals,
        parser: TextParser::shared(),
        caches: &world.caches,
        owner_key: INSTALLATION.into(),
        writes: CheckWrites::new(Fence {
            monitor_id: claimed.monitor_id.clone(),
            token: claimed.lease_token.clone(),
            pipeline: PIPELINE.into(),
        }),
        lifecycle: Lifecycle::default(),
    };
    let alive = || true;
    let mut policy = EvaluatorPolicy::new(&claimed, &alive, None, &CheckConfig::default());
    let run = block_on(run_monitor_check(&mut svc, &mut policy, "evaluator-1")).unwrap();
    assert!(
        matches!(&run.kind, CheckRunKind::Refused(reason) if reason == "lifecycle_unavailable")
    );
    assert_skipped(&world, "lifecycle_unavailable");
    let line = LIFECYCLE_FAILED;
    assert_eq!(world.lines("Monitor lifecycle"), vec![line]);
    assert_eq!(
        *world.signals.exceptions.lock().unwrap(),
        vec![(
            line.to_string(),
            "OperationalError: injected failure of check_lifecycle".to_string()
        )]
    );
}
