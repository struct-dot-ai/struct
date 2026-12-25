//! The runner against a real ClickHouse. Not run by default: each test is `#[ignore]`d.
//!
//! ```sh
//! STRUCT_TELEMETRY_TEST_CLICKHOUSE=http://127.0.0.1:8123 STRUCT_TELEMETRY_TEST_USER=default \
//! STRUCT_TELEMETRY_TEST_PASSWORD=... \
//! cargo test -p struct-telemetry --test live -- --ignored --test-threads 2
//! ```
//!
//! Use a server of your own that nothing else needs: each test creates a database named
//! `struct_live_<test>` and drops it, before and after.

use std::time::Duration;

use serde::Deserialize;
use struct_telemetry::lock::{self, LockSettings};
use struct_telemetry::{
    dedup, ClickHouse, Config, Connection, Error, LockError, MigrateError, PlanError, Runner,
};

fn connection() -> Connection {
    Connection {
        endpoint: std::env::var("STRUCT_TELEMETRY_TEST_CLICKHOUSE")
            .expect("set STRUCT_TELEMETRY_TEST_CLICKHOUSE to a ClickHouse HTTP endpoint"),
        user: std::env::var("STRUCT_TELEMETRY_TEST_USER").unwrap_or_else(|_| "default".into()),
        password: std::env::var("STRUCT_TELEMETRY_TEST_PASSWORD").unwrap_or_default(),
        timeout: Duration::from_secs(300),
    }
}

fn clickhouse() -> ClickHouse {
    ClickHouse::new(connection()).unwrap()
}

fn runner(database: &str, lock: LockSettings) -> Runner {
    Runner::new(Config {
        connection: connection(),
        database: database.to_string(),
        lock,
    })
    .unwrap()
}

/// A fresh database for one test.
async fn fresh(name: &str) -> String {
    let database = format!("struct_live_{name}");
    clickhouse()
        .execute(&format!("DROP DATABASE IF EXISTS {database} SYNC"), &[])
        .await
        .unwrap();
    database
}

async fn drop_database(database: &str) {
    clickhouse()
        .execute(&format!("DROP DATABASE IF EXISTS {database} SYNC"), &[])
        .await
        .unwrap();
}

#[derive(Deserialize)]
struct Count {
    n: u64,
}

async fn count(sql: &str) -> u64 {
    let rows: Vec<Count> = clickhouse().rows(sql, &[]).await.unwrap();
    rows[0].n
}

async fn objects(database: &str) -> u64 {
    count(&format!(
        "SELECT count() AS n FROM system.tables WHERE database = '{database}' AND NOT startsWith(name, '.inner')"
    ))
    .await
}

async fn records(database: &str) -> u64 {
    count(&format!(
        "SELECT count() AS n FROM {database}.struct_migrations"
    ))
    .await
}

/// The migrations' objects (the baseline's 50, less `log_counts_1m_source`, and the dead letters'
/// table) and the runner's own table.
const AT_HEAD: u64 = 51;

/// Every migration's name, as a run that applies them all reports them.
fn every_migration() -> Vec<String> {
    struct_telemetry::migrations::all()
        .iter()
        .map(ToString::to_string)
        .collect()
}

#[tokio::test]
#[ignore]
async fn an_empty_server_reaches_the_head_and_a_second_run_changes_nothing() {
    let database = fresh("empty").await;
    let report = runner(&database, LockSettings::default())
        .migrate()
        .await
        .unwrap();
    assert_eq!(report.applied, every_migration());
    assert_eq!(report.deduplication_set.len(), dedup::TABLES.len());
    assert_eq!(objects(&database).await, AT_HEAD, "no lock left behind");

    let again = runner(&database, LockSettings::default())
        .migrate()
        .await
        .unwrap();
    assert!(again.applied.is_empty() && again.deduplication_set.is_empty());
    assert_eq!(records(&database).await, every_migration().len() as u64);
    let status = runner(&database, LockSettings::default())
        .status()
        .await
        .unwrap();
    assert_eq!(status.pending, Ok(vec![]));
    assert_eq!(status.lock_holder, None);
    drop_database(&database).await;
}

#[tokio::test]
#[ignore]
async fn runners_started_together_apply_each_migration_once() {
    let database = fresh("together").await;
    let (a, b, c) = (
        runner(&database, LockSettings::default()),
        runner(&database, LockSettings::default()),
        runner(&database, LockSettings::default()),
    );
    let (a, b, c) = tokio::join!(a.migrate(), b.migrate(), c.migrate());
    let applied: Vec<usize> = [a, b, c]
        .into_iter()
        .map(|report| report.unwrap().applied.len())
        .collect();
    assert_eq!(
        applied.iter().sum::<usize>(),
        every_migration().len(),
        "each migration was applied once, by one of them: {applied:?}"
    );
    assert_eq!(records(&database).await, every_migration().len() as u64);
    assert_eq!(objects(&database).await, AT_HEAD);
    drop_database(&database).await;
}

#[tokio::test]
#[ignore]
async fn a_lock_left_behind_is_waited_for_named_and_unlocked_by_its_holder() {
    let database = fresh("left_behind").await;
    let clickhouse = clickhouse();
    clickhouse
        .execute(&format!("CREATE DATABASE {database}"), &[])
        .await
        .unwrap();
    // As a process that died holding the lock leaves it.
    clickhouse
        .execute(
            &format!(
                "CREATE TABLE {database}.{} (created DateTime64(3, 'UTC') DEFAULT now64(3)) \
                 ENGINE = MergeTree ORDER BY tuple() COMMENT 'a process that died'",
                lock::TABLE
            ),
            &[],
        )
        .await
        .unwrap();
    let waiting = LockSettings {
        wait: Duration::from_secs(2),
        ..LockSettings::default()
    };
    let runner = runner(&database, waiting);
    match runner.migrate().await {
        Err(MigrateError::Lock(LockError::Timeout { holder, .. })) => {
            assert_eq!(holder, "a process that died")
        }
        other => panic!("expected a timeout naming the holder, got {other:?}"),
    }
    assert_eq!(
        runner.status().await.unwrap().lock_holder.as_deref(),
        Some("a process that died")
    );
    assert!(
        !runner.unlock("another process").await.unwrap(),
        "only by the holder's name"
    );
    assert!(runner.unlock("a process that died").await.unwrap());
    let report = runner.migrate().await.unwrap();
    assert_eq!(report.applied, every_migration());
    assert_eq!(objects(&database).await, AT_HEAD, "no lock left behind");
    drop_database(&database).await;
}

#[tokio::test]
#[ignore]
async fn a_held_lock_is_waited_for_and_its_holder_named() {
    let database = fresh("held").await;
    let clickhouse = clickhouse();
    clickhouse
        .execute(&format!("CREATE DATABASE {database}"), &[])
        .await
        .unwrap();
    let mine = lock::acquire(&clickhouse, &database, "me", LockSettings::default())
        .await
        .unwrap();
    let waiting = LockSettings {
        wait: Duration::from_secs(2),
        ..LockSettings::default()
    };
    match lock::acquire(&clickhouse, &database, "someone else", waiting).await {
        Err(LockError::Timeout { holder, .. }) => assert_eq!(holder, "me"),
        other => panic!("expected a timeout naming the holder, got {other:?}"),
    }
    match runner(&database, waiting).migrate().await {
        Err(MigrateError::Lock(LockError::Timeout { holder, .. })) => assert_eq!(holder, "me"),
        other => panic!("expected a timeout naming the holder, got {other:?}"),
    }
    mine.check(&clickhouse).await.unwrap();
    mine.release(&clickhouse).await.unwrap();
    assert_eq!(lock::holder(&clickhouse, &database).await.unwrap(), None);
    let report = runner(&database, waiting).migrate().await.unwrap();
    assert_eq!(report.applied, every_migration());
    drop_database(&database).await;
}

#[tokio::test]
#[ignore]
async fn a_run_asked_to_stop_part_way_releases_the_lock_and_the_next_finishes() {
    let database = fresh("stopped").await;
    // Asked to stop before its eleventh statement: some objects are made, nothing is recorded.
    let checks = std::sync::atomic::AtomicUsize::new(0);
    let stopped = || checks.fetch_add(1, std::sync::atomic::Ordering::SeqCst) >= 10;
    assert!(matches!(
        runner(&database, LockSettings::default())
            .migrate_unless(&stopped)
            .await,
        Err(MigrateError::Stopped)
    ));
    let clickhouse = clickhouse();
    assert_eq!(
        lock::holder(&clickhouse, &database).await.unwrap(),
        None,
        "no lock left behind"
    );
    assert_eq!(records(&database).await, 0);
    let made = objects(&database).await;
    assert!(made > 1 && made < AT_HEAD, "{made} objects");

    let report = runner(&database, LockSettings::default())
        .migrate()
        .await
        .unwrap();
    assert_eq!(
        report.applied.len(),
        struct_telemetry::migrations::all().len()
    );
    assert_eq!(objects(&database).await, AT_HEAD);
    drop_database(&database).await;
}

#[tokio::test]
#[ignore]
async fn a_run_asked_to_stop_while_it_waits_gives_up_without_the_lock() {
    let database = fresh("stopped_waiting").await;
    let clickhouse = clickhouse();
    clickhouse
        .execute(&format!("CREATE DATABASE {database}"), &[])
        .await
        .unwrap();
    let mine = lock::acquire(&clickhouse, &database, "me", LockSettings::default())
        .await
        .unwrap();
    let began = std::time::Instant::now();
    let stopped = || began.elapsed() >= Duration::from_millis(300);
    let waiting = LockSettings {
        wait: Duration::from_secs(60),
        ..LockSettings::default()
    };
    assert!(matches!(
        runner(&database, waiting).migrate_unless(&stopped).await,
        Err(MigrateError::Stopped)
    ));
    assert!(
        began.elapsed() < Duration::from_secs(5),
        "gave up when asked, not at the end of its wait: {:?}",
        began.elapsed()
    );
    // The holder's lock is untouched.
    mine.check(&clickhouse).await.unwrap();
    mine.release(&clickhouse).await.unwrap();
    drop_database(&database).await;
}

#[tokio::test]
#[ignore]
async fn a_lock_dropped_from_under_its_holder_stops_it() {
    let database = fresh("lost").await;
    let clickhouse = clickhouse();
    clickhouse
        .execute(&format!("CREATE DATABASE {database}"), &[])
        .await
        .unwrap();
    let held = lock::acquire(&clickhouse, &database, "me", LockSettings::default())
        .await
        .unwrap();
    held.check(&clickhouse).await.unwrap();
    clickhouse
        .execute(&format!("DROP TABLE {database}.{} SYNC", lock::TABLE), &[])
        .await
        .unwrap();
    assert!(matches!(
        held.check(&clickhouse).await,
        Err(LockError::Lost)
    ));
    drop_database(&database).await;
}

#[tokio::test]
#[ignore]
async fn a_changed_migration_or_a_newer_database_is_refused() {
    let database = fresh("refused").await;
    runner(&database, LockSettings::default())
        .migrate()
        .await
        .unwrap();
    let clickhouse = clickhouse();
    clickhouse
        .execute(
            &format!(
                "INSERT INTO {database}.struct_migrations (version, name, checksum, applied_by) \
                 VALUES (1, 'baseline', 'another file', 'test')"
            ),
            &[("async_insert", "0")],
        )
        .await
        .unwrap();
    assert!(matches!(
        runner(&database, LockSettings::default()).migrate().await,
        Err(MigrateError::Plan(PlanError::Changed { version: 1, .. }))
    ));
    clickhouse
        .execute(&format!("TRUNCATE TABLE {database}.struct_migrations"), &[])
        .await
        .unwrap();
    runner(&database, LockSettings::default())
        .migrate()
        .await
        .unwrap();
    clickhouse
        .execute(
            &format!(
                "INSERT INTO {database}.struct_migrations (version, name, checksum, applied_by) \
                 VALUES (999, 'from_a_newer_struct', 'x', 'test')"
            ),
            &[("async_insert", "0")],
        )
        .await
        .unwrap();
    assert!(matches!(
        runner(&database, LockSettings::default()).migrate().await,
        Err(MigrateError::Plan(PlanError::Ahead { version: 999, .. }))
    ));
    drop_database(&database).await;
}

#[tokio::test]
#[ignore]
async fn a_migration_that_stopped_part_way_runs_again_to_the_end() {
    let database = fresh("partial").await;
    runner(&database, LockSettings::default())
        .migrate()
        .await
        .unwrap();
    let clickhouse = clickhouse();
    // As if the run had stopped after creating these and before recording the migration.
    for statement in [
        format!("TRUNCATE TABLE {database}.struct_migrations"),
        format!("DROP VIEW {database}.span_metrics_1m_refresh SYNC"),
        format!("DROP VIEW {database}.traces SYNC"),
        format!("DROP TABLE {database}.rollup_overflow_mv SYNC"),
    ] {
        clickhouse.execute(&statement, &[]).await.unwrap();
    }
    assert_eq!(objects(&database).await, AT_HEAD - 3);
    let report = runner(&database, LockSettings::default())
        .migrate()
        .await
        .unwrap();
    assert_eq!(report.applied, every_migration());
    assert_eq!(objects(&database).await, AT_HEAD);
    assert_eq!(records(&database).await, every_migration().len() as u64);
    drop_database(&database).await;
}

/// Array parameters too large for the URL travel in the request's external table, the pieces of a
/// split array as the one array they make. Empty pieces spelled with only whitespace between their
/// brackets, first, between others and last, add no item, and a group of only empty pieces reads
/// as an empty array, as when the same statement's parameters fit in the URL.
#[tokio::test]
#[ignore]
async fn empty_pieces_spelled_with_whitespace_join_as_the_arrays_their_pieces_make() {
    #[derive(Deserialize, Debug, PartialEq)]
    struct Joined {
        first: Vec<u64>,
        middle: Vec<u64>,
        last: Vec<u64>,
        none: Vec<u64>,
        strings: Vec<String>,
    }
    let sql = "SELECT arrayConcat({e0:Array(UInt64)}, {n:Array(UInt64)}) AS first, \
               arrayConcat({n:Array(UInt64)}, {e1:Array(UInt64)}, {n:Array(UInt64)}) AS middle, \
               arrayConcat({n:Array(UInt64)}, {e2:Array(UInt64)}) AS last, \
               arrayConcat({e0:Array(UInt64)}, {e1:Array(UInt64)}, {e2:Array(UInt64)}) AS none, \
               arrayConcat({s0:Array(String)}, {s1:Array(String)}) AS strings";
    let clickhouse = clickhouse();
    for count in [3u64, 12_000] {
        let numbers: Vec<u64> = (0..count).map(|n| n * 7 % 1_000_003).collect();
        let spelled = format!(
            "[{}]",
            numbers
                .iter()
                .map(u64::to_string)
                .collect::<Vec<_>>()
                .join(", ")
        );
        let settings = [
            ("param_e0", "[ ]"),
            ("param_e1", "[  ]"),
            ("param_e2", "[ ]"),
            ("param_n", spelled.as_str()),
            ("param_s0", "[ ]"),
            ("param_s1", "[' ', ' a ']"),
        ];
        // The large array does not fit in the URL, so every array moves into the table.
        let moves = count > 3;
        assert_eq!(ClickHouse::text_bytes(sql, &settings) != sql.len(), moves);
        let rows: Vec<Joined> = clickhouse.rows(sql, &settings).await.unwrap();
        let twice = [numbers.clone(), numbers.clone()].concat();
        assert_eq!(
            rows,
            [Joined {
                first: numbers.clone(),
                middle: twice,
                last: numbers.clone(),
                none: Vec::new(),
                strings: vec![" ".into(), " a ".into()],
            }],
            "{count} numbers"
        );
    }
}

/// A numeric array parameter over the URL budget that is not one whole array, its closing bracket
/// missing or doubled, fails, alone and joined by `arrayConcat` with a whole array the statement
/// also reads on its own: never an empty or partial answer. Correctly closed, the same arrays
/// return every element, and so does a long String array whose items hold brackets in quotes.
#[tokio::test]
#[ignore]
async fn an_array_parameter_without_its_one_closing_bracket_fails_instead_of_reading_empty() {
    #[derive(Deserialize, Debug, PartialEq)]
    struct Read {
        n: u64,
        joined: Vec<u64>,
        has: u8,
    }
    let numbers: Vec<String> = (0..12_000u64).map(|n| (n * 3).to_string()).collect();
    let items = numbers.join(",");
    let whole = format!("[{items}]");
    let sibling = format!(
        "[{}]",
        (0..9_000u64)
            .map(|n| n.to_string())
            .collect::<Vec<_>>()
            .join(",")
    );
    let alone = "SELECT length({p:Array(UInt64)}) AS n";
    let joined = "SELECT length({p:Array(UInt64)}) AS n, \
                  arrayConcat({p:Array(UInt64)}, {v:Array(UInt64)}) AS joined, \
                  has({v:Array(UInt64)}, 8999) AS has";
    let clickhouse = clickhouse();
    for bad in [format!("[{items}"), format!("[{items}]]")] {
        let settings = [("param_p", bad.as_str()), ("param_v", sibling.as_str())];
        // Left in the URL as it is, the parameter makes the request too long to send.
        let answer = clickhouse.text(alone, &settings).await;
        assert!(
            matches!(answer, Err(Error::Transport(_))),
            "alone: {answer:?}"
        );
        let answer = clickhouse.rows::<Read>(joined, &settings).await;
        assert!(
            matches!(answer, Err(Error::Transport(_))),
            "joined: {answer:?}"
        );
    }
    let settings = [("param_p", whole.as_str()), ("param_v", sibling.as_str())];
    assert_eq!(clickhouse.text(alone, &settings).await.unwrap(), "12000\n");
    let expected: Vec<u64> = (0..12_000u64).map(|n| n * 3).chain(0..9_000).collect();
    assert_eq!(
        clickhouse.rows::<Read>(joined, &settings).await.unwrap(),
        [Read {
            n: 12_000,
            joined: expected,
            has: 1
        }]
    );
    #[derive(Deserialize, Debug, PartialEq)]
    struct Strings {
        strings: Vec<String>,
    }
    let quoted: Vec<String> = (0..8_000).map(|n| format!("x]{n}[")).collect();
    let spelled = format!(
        "[{}]",
        quoted
            .iter()
            .map(|s| format!("'{s}'"))
            .collect::<Vec<_>>()
            .join(",")
    );
    let settings = [("param_q", spelled.as_str()), ("param_r", "[']', '[']")];
    let sql = "SELECT arrayConcat({q:Array(String)}, {r:Array(String)}) AS strings";
    assert_ne!(ClickHouse::text_bytes(sql, &settings), sql.len());
    let strings = [quoted, vec!["]".into(), "[".into()]].concat();
    assert_eq!(
        clickhouse.rows::<Strings>(sql, &settings).await.unwrap(),
        [Strings { strings }]
    );
}

#[tokio::test]
#[ignore]
async fn an_insert_sent_again_is_stored_once() {
    let database = fresh("retry").await;
    runner(&database, LockSettings::default())
        .migrate()
        .await
        .unwrap();
    let clickhouse = clickhouse();
    #[derive(Deserialize)]
    struct Now {
        at: String,
    }
    // One timestamp for every attempt, so the retry is the same data.
    let now: Vec<Now> = clickhouse
        .rows("SELECT toString(toStartOfMinute(now())) AS at", &[])
        .await
        .unwrap();
    let at = &now[0].at;
    let insert = format!(
        "INSERT INTO {database}.otel_traces (Timestamp, TraceId, SpanId, ServiceName, SpanName, Duration) \
         VALUES ('{at}', 'trace', 'span-1', 'checkout', 'GET /', 10), \
         ('{at}', 'trace', 'span-2', 'checkout', 'GET /', 20)"
    );
    // As the collector inserts (asynchronously, waiting for the flush), then the same batch again
    // after an answer that never arrived.
    let collector = [
        ("async_insert", "1"),
        ("wait_for_async_insert", "1"),
        ("async_insert_deduplicate", "1"),
    ];
    clickhouse.execute(&insert, &collector).await.unwrap();
    clickhouse.execute(&insert, &collector).await.unwrap();
    clickhouse
        .execute(&insert, &[("async_insert", "0")])
        .await
        .unwrap();
    assert_eq!(
        count(&format!("SELECT count() AS n FROM {database}.otel_traces")).await,
        2
    );
    drop_database(&database).await;
}

/// The columns the Observation writer names in an event insert, as it named them before the tail
/// columns: every column but `IngestedAt`.
const EVENT_WRITER_COLUMNS: &str = "ServiceName, EncodingId, BindingId, ResourceId, Timestamp, \
    TraceId, SpanId, TraceFlags, EnclosingSpanId, BatchSeed, Position, StatePack, Int1, Int2, \
    Int3, Int4, Int5, Int6, Int7, Int8, Float1, Float2, Float3, Float4, Float5, Float6, Float7, \
    Float8, Bools, Str1, Str2, Str3, Str4, Str5, Str6, Str7, Str8";
/// The same for a span contribution, without its links.
const SPAN_WRITER_COLUMNS: &str = "ServiceName, EncodingId, BindingId, ResourceId, Contribution, \
    Contributions, Timestamp, Duration, TraceId, SpanId, ParentSpanId, TraceFlags, TraceState, \
    StatusCode, StatusMessage, Completion, ContributionCompletion, StatePack, Int1, Int2, Int3, \
    Int4, Int5, Int6, Int7, Int8, Float1, Float2, Float3, Float4, Float5, Float6, Float7, Float8, \
    Bools, Str1, Str2, Str3, Str4, Str5, Str6, Str7, Str8";

/// An event of encoding 1001 as the writer stores it: an order's ID and note in `Str1` and
/// `Str2`, its total in `Int1` and whether it is paid in bit 0 of `Bools`, with `pack` its states.
fn old_event(position: u16, id: &str, total: i64, paid: bool, note: &str, pack: u32) -> String {
    format!(
        "('old-shop', 1001, 1001, 7, toDateTime64('2026-12-01 10:00:00', 9, 'UTC') + {position}, \
         unhex('00000000000000000000000000000000'), unhex('0000000000000000'), 0, \
         unhex('0000000000000000'), unhex('00112233445566778899aabbccddeeff'), {position}, {pack}, \
         {total}, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, {}, '{id}', '{note}', '', '', '', '', \
         '', '')",
        u8::from(paid)
    )
}

/// A span contribution: encoding 1002 creates a span named in `Str1` with its route in `Str2` and
/// status code in `Int1`; encoding 1003 updates its route in `Str1`.
fn old_span(
    span: u8,
    encoding: u64,
    index: u8,
    of: u8,
    duration: u64,
    strs: [&str; 2],
    int: i64,
) -> String {
    format!(
        "('old-shop', {encoding}, {encoding}, 7, {index}, {of}, \
         toDateTime64('2026-12-01 10:00:00', 9, 'UTC'), {duration}, \
         unhex('5bf92f3577b34da6a3ce929d0e0e4736'), unhex('00000000000000{span:02x}'), \
         unhex('0000000000000000'), 1, '', 'Unset', '', 'complete', 'complete', 0, {int}, 0, 0, \
         0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, '{}', '{}', '', '', '', '', '', '')",
        strs[0], strs[1]
    )
}

/// What the readers' views and the span rollups' source give for `old-shop`, in the columns they
/// had before the tail columns: fixed-size IDs as hex.
async fn old_shop(database: &str) -> Vec<serde_json::Value> {
    let clickhouse = clickhouse();
    let as_text = |columns: &str| -> String {
        columns
            .split(", ")
            .map(|c| match c {
                "TraceId" | "SpanId" | "EnclosingSpanId" | "BatchSeed" | "ParentSpanId" => {
                    format!("hex({c}) AS {c}")
                }
                _ => c.to_string(),
            })
            .collect::<Vec<_>>()
            .join(", ")
    };
    let mut out = Vec::new();
    for sql in [
        format!(
            "SELECT {}, Body, IngestedAt FROM {database}.obs_events WHERE ServiceName = 'old-shop' \
             ORDER BY Position",
            as_text(EVENT_WRITER_COLUMNS)
        ),
        format!(
            "SELECT {}, DurationMs, CaptureCompletion, IngestedAt FROM {database}.obs_spans \
             WHERE ServiceName = 'old-shop' ORDER BY SpanId, Contribution",
            as_text(SPAN_WRITER_COLUMNS)
        ),
        format!(
            "SELECT Timestamp, ServiceName, SpanName, SpanKind, StatusCode, Duration, \
             CaptureCompletion, SpanAttributes, ResourceAttributes \
             FROM {database}.span_metrics_1m_source WHERE ServiceName = 'old-shop' \
             ORDER BY Duration"
        ),
    ] {
        out.extend(
            clickhouse
                .rows::<serde_json::Value>(&sql, &[])
                .await
                .unwrap(),
        );
    }
    out
}

/// The migrations numbered `version` and up.
fn migrations_from(version: u32) -> Vec<struct_telemetry::migrations::Migration> {
    struct_telemetry::migrations::all()
        .into_iter()
        .filter(|m| m.version >= version)
        .collect()
}

/// A database at the schema before migration `version`, recorded as the runner records it.
async fn schema_before(database: &str, version: u32) {
    let clickhouse = clickhouse();
    let ledger = format!(
        "CREATE TABLE IF NOT EXISTS {database}.struct_migrations (version UInt32, name String, \
         checksum String, applied_at DateTime64(3, 'UTC') DEFAULT now64(3), applied_by String) \
         ENGINE = MergeTree ORDER BY version"
    );
    for statement in [format!("CREATE DATABASE {database}"), ledger] {
        clickhouse.execute(&statement, &[]).await.unwrap();
    }
    for migration in struct_telemetry::migrations::all()
        .into_iter()
        .filter(|m| m.version < version)
    {
        for statement in migration.statements(database) {
            clickhouse.execute(&statement, &[]).await.unwrap();
        }
        let record = format!(
            "INSERT INTO {database}.struct_migrations (version, name, checksum, applied_by) \
             VALUES ({}, '{}', '{}', 'test')",
            migration.version,
            migration.name,
            migration.checksum()
        );
        clickhouse.execute(&record, &[]).await.unwrap();
    }
}

/// A database whose typed tables hold rows written before the tail columns, upgraded to the head:
/// at once, and after a run that stopped once 0042's first statement had succeeded and before the
/// migration was recorded.
///
/// - Every view and the span rollups' source read the old rows as before, and the old rows read
///   empty tail arrays.
/// - The writer's old column list still inserts, and the new row reads empty tail arrays too.
/// - 0042 is recorded once, and every record's checksum is its file's.
#[tokio::test]
#[ignore]
async fn typed_rows_written_before_the_tail_columns_read_the_same_after_the_upgrade() {
    for stopped in [false, true] {
        let database = fresh(if stopped {
            "tail_stopped"
        } else {
            "tail_upgrade"
        })
        .await;
        let clickhouse = clickhouse();
        let upgrade = migrations_from(42);
        assert_eq!(
            upgrade.iter().map(ToString::to_string).collect::<Vec<_>>(),
            [
                "0042_observation_tail_fields",
                "0043_minute_timestamp_bounds",
                "0044_log_counts_by_id"
            ]
        );
        // The schema through 0041, recorded as the runner records it.
        schema_before(&database, 42).await;
        for view in ["span_metrics_1m_refresh"] {
            clickhouse
                .execute(&format!("SYSTEM STOP VIEW {database}.{view}"), &[])
                .await
                .unwrap();
        }

        // Rows written before the upgrade: events with a null note (state 2 at field 3), a span of
        // one contribution and a span of a creator and an update.
        let catalog = [
            format!(
                "INSERT INTO {database}.observation_encodings (EncodingId, SpanKind, \
                 SpanNameLiteral, SpanNameField, FieldNames, FieldSlots, StaticAttributes, \
                 LastSeen) VALUES \
                 (1001, '', '', -1, ['order.id', 'order.total', 'order.paid', 'order.note'], \
                  ['Str1', 'Int1', 'Bools.0', 'Str2'], map(), now()), \
                 (1002, 'Server', '', 0, ['struct.span.name', 'http.route', \
                  'http.response.status_code'], ['Str1', 'Str2', 'Int1'], map(), now()), \
                 (1003, 'Server', '', -1, ['http.route'], ['Str1'], map(), now())"
            ),
            format!(
                "INSERT INTO {database}.observation_bindings VALUES \
                 (1001, 1001, 'obs.orders', '', 1, NULL, NULL, NULL, now()), \
                 (1002, 1002, 'obs.requests', '', 1, NULL, NULL, NULL, now()), \
                 (1003, 1003, 'obs.routes', '', 1, NULL, NULL, NULL, now())"
            ),
            format!(
                "INSERT INTO {database}.observation_resources VALUES \
                 (7, '', map('service.name', 'old-shop'), 'old', '', '', map(), now())"
            ),
            format!(
                "INSERT INTO {database}.observation_events ({EVENT_WRITER_COLUMNS}) VALUES {}, {}, {}",
                old_event(0, "o-1", 250, true, "gift", 0),
                old_event(1, "o-2", -3, false, "", 2 << 12),
                old_event(2, "o-3", 0, false, "rush", 0),
            ),
            format!(
                "INSERT INTO {database}.observation_spans ({SPAN_WRITER_COLUMNS}) VALUES {}, {}, {}",
                old_span(1, 1002, 0, 1, 5_000_000, ["GET /orders", "/orders"], 200),
                old_span(2, 1002, 0, 2, 7_000_000, ["GET /orders/{id}", "/orders/{id}"], 404),
                old_span(2, 1003, 1, 2, 7_000_000, ["/orders/{id}/items", ""], 0),
            ),
        ];
        for statement in &catalog {
            clickhouse.execute(statement, &[]).await.unwrap();
        }
        let read_before = old_shop(&database).await;
        assert_eq!(read_before.len(), 3 + 3 + 2, "{read_before:?}");

        // A run that stopped after 0042's first statement, before recording it.
        if stopped {
            let first = &upgrade[0].statements(&database)[0];
            assert!(first.contains("ALTER TABLE") && first.contains("observation_events"));
            clickhouse.execute(first, &[]).await.unwrap();
        }
        let report = runner(&database, LockSettings::default())
            .migrate()
            .await
            .unwrap();
        assert_eq!(
            report.applied,
            upgrade.iter().map(ToString::to_string).collect::<Vec<_>>()
        );
        assert_eq!(old_shop(&database).await, read_before, "stopped: {stopped}");
        for table in ["observation_events", "observation_spans"] {
            let empty = count(&format!(
                "SELECT countIf(empty(TailStates) AND empty(TailInts) AND empty(TailFloats) \
                 AND empty(TailBools) AND empty(TailStrs)) AS n FROM {database}.{table}"
            ))
            .await;
            assert_eq!(empty, 3, "{table}, stopped: {stopped}");
        }

        // The writer's old column list still inserts, and its row has empty tail arrays.
        clickhouse
            .execute(
                &format!(
                    "INSERT INTO {database}.observation_events ({EVENT_WRITER_COLUMNS}) VALUES {}",
                    old_event(3, "o-4", 12, true, "late", 0)
                ),
                &[],
            )
            .await
            .unwrap();
        clickhouse
            .execute(
                &format!(
                    "INSERT INTO {database}.observation_spans ({SPAN_WRITER_COLUMNS}) VALUES {}",
                    old_span(3, 1002, 0, 1, 9_000_000, ["GET /late", "/late"], 201)
                ),
                &[],
            )
            .await
            .unwrap();
        for table in ["observation_events", "observation_spans"] {
            let empty = count(&format!(
                "SELECT countIf(empty(TailStates) AND empty(TailStrs)) AS n FROM {database}.{table}"
            ))
            .await;
            assert_eq!(empty, 4, "{table}, stopped: {stopped}");
        }
        let after = old_shop(&database).await;
        assert_eq!(after.len(), read_before.len() + 3);

        // One record of 0042, and every checksum the file's.
        assert_eq!(
            count(&format!(
                "SELECT count() AS n FROM {database}.struct_migrations WHERE version = 42"
            ))
            .await,
            1
        );
        #[derive(Deserialize)]
        struct Record {
            version: u32,
            checksum: String,
        }
        let records: Vec<Record> = clickhouse
            .rows(
                &format!(
                    "SELECT version, checksum FROM {database}.struct_migrations ORDER BY version"
                ),
                &[],
            )
            .await
            .unwrap();
        let files: Vec<(u32, String)> = struct_telemetry::migrations::all()
            .iter()
            .map(|m| (m.version, m.checksum()))
            .collect();
        let recorded: Vec<(u32, String)> = records
            .into_iter()
            .map(|r| (r.version, r.checksum))
            .collect();
        assert_eq!(recorded, files);
        let again = runner(&database, LockSettings::default())
            .migrate()
            .await
            .unwrap();
        assert!(again.applied.is_empty());
        drop_database(&database).await;
    }
}

#[tokio::test]
#[ignore = "needs ClickHouse"]
async fn minute_refreshes_and_sweeps_include_the_last_nanosecond_but_not_the_next_minute() {
    let database = fresh("minute_end").await;
    runner(&database, LockSettings::default())
        .migrate()
        .await
        .unwrap();
    let ch = clickhouse();
    let end = count("SELECT toUInt64(toStartOfMinute(now())) AS n").await;
    for sql in [
        "observation_encodings (EncodingId, SpanNameField, LastSeen) VALUES (1, -1, now())",
        "observation_resources (ResourceId, LastSeen) VALUES (1, now())",
    ] {
        ch.execute(&format!("INSERT INTO {database}.{sql}"), &[])
            .await
            .unwrap();
    }
    for (table, columns, values) in [
        ("otel_traces", "StatusCode", "if(ns = 1, 'Error', 'Ok')"),
        (
            "observation_spans",
            "EncodingId, ResourceId, Contributions, Completion, StatusCode",
            "1, 1, 1, 'complete', if(ns = 1, 'Error', 'Ok')",
        ),
        ("observation_events", "EncodingId, ResourceId", "1, 1"),
        ("otel_logs", "SeverityText", "'Info'"),
    ] {
        ch.execute(&format!("SYSTEM STOP MERGES {database}.{table}"), &[])
            .await
            .unwrap();
        for (layout, offsets) in [
            ("split", "60000000000, 1000000000"),
            ("split", "999999999, 1"),
            ("split", "0"),
            ("mixed", "60000000000, 1000000000, 999999999, 1, 0"),
        ] {
            ch.execute(&format!(
                "INSERT INTO {database}.{table} (ServiceName, Timestamp, {columns}) \
                 SELECT '{table}_{layout}', fromUnixTimestamp64Nano(toInt64({end}) * 1000000000 - toInt64(ns)), {values} \
                 FROM (SELECT arrayJoin([{offsets}]) AS ns)"
            ), &[]).await.unwrap();
        }
    }
    #[derive(Deserialize)]
    struct Writer {
        name: String,
        as_select: String,
    }
    let writers: Vec<Writer> = ch
        .rows(
            &format!(
                "SELECT name, as_select FROM system.tables WHERE database = '{database}' \
         AND name IN ('span_metrics_1m_refresh', 'span_metrics_1m_sweep', \
                      'log_counts_1m_refresh', 'log_counts_1m_sweep')"
            ),
            &[],
        )
        .await
        .unwrap();
    assert_eq!(writers.len(), 4);
    for writer in writers {
        let query = writer
            .as_select
            .replace("now()", &format!("toDateTime({end})"));
        let totals = if writer.name.starts_with("span") {
            "countMerge(Calls) = 4 AND countMerge(Errors) = 1"
        } else {
            "countMerge(Logs) = 4"
        };
        let groups = count(&format!(
            "SELECT count() AS n FROM (SELECT ServiceName FROM ({query}) GROUP BY ServiceName \
             HAVING {totals} AND min(Minute) = toDateTime({end} - 60) AND max(Minute) = min(Minute))"
        )).await;
        assert_eq!(groups, 4, "{}", writer.name);
    }
    drop_database(&database).await;
}

/// A run of one refresh, from an empty rollup: the counts it stores, as `minutes ago the bucket
/// started, service, severity, scope, event name, count`.
async fn log_counts(database: &str, refresh: &str, now: &str) -> Vec<String> {
    let clickhouse = clickhouse();
    for statement in [
        format!("TRUNCATE TABLE {database}.log_counts_1m_mv"),
        // A stopped view doesn't refresh when asked to.
        format!("SYSTEM START VIEW {database}.{refresh}"),
        format!("SYSTEM REFRESH VIEW {database}.{refresh}"),
        format!("SYSTEM WAIT VIEW {database}.{refresh}"),
        format!("SYSTEM STOP VIEW {database}.{refresh}"),
    ] {
        clickhouse.execute(&statement, &[]).await.unwrap();
    }
    #[derive(Deserialize)]
    struct Line {
        line: String,
    }
    clickhouse
        .rows::<Line>(
            &format!(
                "SELECT concat(toString(dateDiff('minute', Minute, toDateTime('{now}'))), ' ', \
                 ServiceName, ' ', SeverityText, ' ', toString(SeverityNumber), ' ', ScopeName, \
                 ' ', EventName, ' ', toString(countMerge(Logs))) AS line \
                 FROM {database}.log_counts_1m GROUP BY Minute, ServiceName, SeverityText, \
                 SeverityNumber, ScopeName, EventName ORDER BY Minute, ServiceName, EventName, \
                 ScopeName"
            ),
            &[],
        )
        .await
        .unwrap()
        .into_iter()
        .map(|row| row.line)
        .collect()
}

/// The minute log refreshes before 0044 and after it store the same counts, for the same rows:
///
/// - A log and an Observation event of one service, severity, scope and event name count together,
///   and so do events of two resources with one scope name.
/// - A catalog row written twice counts its events once. An event whose encoding or resource the
///   catalog doesn't hold isn't counted.
/// - A dimension that overflowed is stored as `__overflow__` from two minutes later.
///
/// The upgrade keeps each refresh's last successful time, and the hourly refresh then counts an
/// event that arrived late.
#[tokio::test]
#[ignore]
async fn the_minute_log_counts_are_the_same_after_the_upgrade() {
    let database = fresh("log_counts").await;
    schema_before(&database, 44).await;
    let clickhouse = clickhouse();
    let refreshes = ["log_counts_1m_refresh", "log_counts_1m_sweep"];
    #[derive(Deserialize)]
    struct Now {
        at: String,
    }
    let now: Vec<Now> = clickhouse
        .rows("SELECT toString(toStartOfMinute(now())) AS at", &[])
        .await
        .unwrap();
    let now = &now[0].at;
    let event = |minutes_ago: u32, encoding: u32, resource: u32| {
        format!(
            "INSERT INTO {database}.observation_events (ServiceName, EncodingId, ResourceId, \
             Timestamp) VALUES ('shop', {encoding}, {resource}, \
             toDateTime64('{now}', 9) - toIntervalMinute({minutes_ago}) + toIntervalSecond(7))"
        )
    };
    let log = |minutes_ago: u32| {
        format!(
            "INSERT INTO {database}.otel_logs (Timestamp, ServiceName, SeverityText, \
             SeverityNumber, ScopeName, EventName) VALUES (toDateTime64('{now}', 9) - \
             toIntervalMinute({minutes_ago}), 'shop', 'INFO', 9, 'orders', 'order.placed')"
        )
    };
    let catalog = "SETTINGS async_insert = 0 VALUES";
    let mut rows = vec![
        format!(
            "INSERT INTO {database}.observation_encodings (EncodingId, EventName, SeverityText, \
             SeverityNumber, LastSeen) {catalog} (1, 'order.placed', 'INFO', 9, now()), \
             (2, 'order.failed', 'ERROR', 17, now())"
        ),
        format!(
            "INSERT INTO {database}.observation_encodings (EncodingId, EventName, SeverityText, \
             SeverityNumber, LastSeen) {catalog} (1, 'order.placed', 'INFO', 9, now() + 1)"
        ),
        format!(
            "INSERT INTO {database}.observation_resources (ResourceId, ScopeName, LastSeen) \
             {catalog} (7, 'orders', now()), (8, 'orders', now()), (9, 'jobs', now())"
        ),
        format!(
            "INSERT INTO {database}.rollup_overflow_mv (RollupFamily, Dimension, DistinctValues, \
             DetectedAt, RecordedAt) {catalog} ('log_counts', 'scope.name', 2001, now(), \
             toDateTime('{now}') - toIntervalMinute(30))"
        ),
    ];
    for minutes_ago in [70, 2] {
        rows.push(log(minutes_ago));
        for (encoding, resource) in [(1, 7), (1, 7), (1, 8), (1, 9), (2, 7), (3, 7), (1, 6)] {
            rows.push(event(minutes_ago, encoding, resource));
        }
    }
    for statement in refreshes
        .iter()
        .map(|view| format!("SYSTEM STOP VIEW {database}.{view}"))
        .chain(rows)
    {
        clickhouse.execute(&statement, &[]).await.unwrap();
    }

    let recent = [
        "2 shop ERROR 17 __overflow__ order.failed 1",
        "2 shop INFO 9 __overflow__ order.placed 5",
    ];
    let hourly = [
        &[
            "70 shop ERROR 17 orders order.failed 1",
            "70 shop INFO 9 jobs order.placed 1",
            "70 shop INFO 9 orders order.placed 4",
        ],
        &recent[..],
    ]
    .concat();
    assert_eq!(log_counts(&database, refreshes[1], now).await, hourly);
    // The first run of an installation covers three hours, the next ones the last minutes.
    assert_eq!(log_counts(&database, refreshes[0], now).await, hourly);
    assert_eq!(log_counts(&database, refreshes[0], now).await, recent);

    let last = format!(
        "SELECT toUInt64(sum(toUnixTimestamp(last_success_time))) AS n FROM system.view_refreshes \
         WHERE database = '{database}' AND startsWith(view, 'log_counts_1m_')"
    );
    let last_before = count(&last).await;
    let report = runner(&database, LockSettings::default())
        .migrate()
        .await
        .unwrap();
    assert_eq!(report.applied, ["0044_log_counts_by_id"]);
    assert_eq!(count(&last).await, last_before);

    assert_eq!(log_counts(&database, refreshes[1], now).await, hourly);
    assert_eq!(log_counts(&database, refreshes[0], now).await, recent);

    clickhouse.execute(&event(70, 1, 8), &[]).await.unwrap();
    let mut late = hourly.clone();
    late[2] = "70 shop INFO 9 orders order.placed 5";
    assert_eq!(log_counts(&database, refreshes[1], now).await, late);
    drop_database(&database).await;
}
