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

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::Deserialize;
use struct_telemetry::lock::{self, LockSettings};
use struct_telemetry::{
    dedup, statistics, ClickHouse, Config, Connection, LockError, MigrateError, PlanError, Report,
    Runner,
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

/// A runner that reaches the test server through `endpoint`.
fn runner_through(endpoint: &str, database: &str) -> Runner {
    Runner::new(Config {
        connection: Connection {
            endpoint: endpoint.to_string(),
            ..connection()
        },
        database: database.to_string(),
        lock: LockSettings::default(),
    })
    .unwrap()
}

/// A stand-in in front of the test server that holds each statement switching automatic
/// statistics off until `parties` of them have arrived, or `hold` has passed, and then sends it on.
/// Everything else passes straight through.
struct StatisticsBarrier {
    endpoint: String,
    /// The statements switching automatic statistics off that it received.
    seen: Arc<AtomicUsize>,
    /// Those it held until all `parties` had arrived.
    together: Arc<AtomicUsize>,
}

async fn statistics_barrier(parties: usize, hold: Duration) -> StatisticsBarrier {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let upstream = connection()
        .endpoint
        .trim_start_matches("http://")
        .trim_end_matches('/')
        .to_string();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let barrier = Arc::new(tokio::sync::Barrier::new(parties));
    let (seen, together) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let counts = (seen.clone(), together.clone());
    tokio::spawn(async move {
        loop {
            let (client, _) = listener.accept().await.unwrap();
            let server = tokio::net::TcpStream::connect(&upstream).await.unwrap();
            let (barrier, (seen, together)) = (barrier.clone(), counts.clone());
            tokio::spawn(async move {
                let (mut from_client, mut to_client) = client.into_split();
                let (mut from_server, mut to_server) = server.into_split();
                tokio::spawn(async move {
                    let _ = tokio::io::copy(&mut from_server, &mut to_client).await;
                });
                let marker = b"MODIFY SETTING auto_statistics_types";
                let (mut recent, mut chunk) = (Vec::new(), [0u8; 8192]);
                loop {
                    let n = match from_client.read(&mut chunk).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => n,
                    };
                    recent.extend_from_slice(&chunk[..n]);
                    if recent.windows(marker.len()).any(|w| w == marker) {
                        recent.clear();
                        seen.fetch_add(1, Ordering::SeqCst);
                        if tokio::time::timeout(hold, barrier.wait()).await.is_ok() {
                            together.fetch_add(1, Ordering::SeqCst);
                        }
                    } else {
                        let older = recent.len().saturating_sub(marker.len());
                        recent.drain(..older);
                    }
                    if to_server.write_all(&chunk[..n]).await.is_err() {
                        break;
                    }
                }
                let _ = to_server.shutdown().await;
            });
        }
    });
    StatisticsBarrier {
        endpoint,
        seen,
        together,
    }
}

/// `observation_events`' rows.
async fn events(database: &str) -> u64 {
    count(&format!(
        "SELECT count() AS n FROM {database}.observation_events"
    ))
    .await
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

/// The migrations' objects (the baseline's 50 and the dead letters' table) and the runner's own
/// table.
const AT_HEAD: u64 = 52;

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
    // ClickHouse 25.8 has no automatic statistics, and no setting to switch them off.
    let statistics_known = count(
        "SELECT count() AS n FROM system.merge_tree_settings WHERE name = 'auto_statistics_types'",
    )
    .await
        == 1;
    let expected: &[&str] = if statistics_known {
        &statistics::TABLES
    } else {
        &[]
    };
    assert_eq!(report.statistics_off, expected);
    assert_eq!(objects(&database).await, AT_HEAD, "no lock left behind");
    assert_eq!(
        count(&format!(
            "SELECT count() AS n FROM system.tables WHERE database = '{database}' \
             AND name = 'observation_events' AND engine_full LIKE '%auto_statistics_types = \\'\\'%'"
        ))
        .await,
        u64::from(statistics_known),
        "observation_events builds no automatic statistics"
    );

    let again = runner(&database, LockSettings::default())
        .migrate()
        .await
        .unwrap();
    assert!(
        again.applied.is_empty()
            && again.deduplication_set.is_empty()
            && again.statistics_off.is_empty()
    );
    assert_eq!(records(&database).await, every_migration().len() as u64);
    let status = runner(&database, LockSettings::default())
        .status()
        .await
        .unwrap();
    assert_eq!(status.pending, Ok(vec![]));
    assert_eq!(status.lock_holder, None);
    drop_database(&database).await;
}

/// A database at the head whose events table lost the statistics setting gets it back on the next
/// run, with nothing else to apply. A table whose settings name `auto_statistics_types` keeps the
/// operator's value.
#[tokio::test]
#[ignore]
async fn the_statistics_setting_is_restored_and_an_operators_choice_kept() {
    let database = fresh("statistics").await;
    runner(&database, LockSettings::default())
        .migrate()
        .await
        .unwrap();
    // ClickHouse 25.8 has no automatic statistics, and no setting to switch them off.
    if count(
        "SELECT count() AS n FROM system.merge_tree_settings WHERE name = 'auto_statistics_types'",
    )
    .await
        == 0
    {
        drop_database(&database).await;
        return;
    }
    let setting = |value: &str| {
        format!(
            "SELECT count() AS n FROM system.tables WHERE database = '{database}' \
             AND name = 'observation_events' AND engine_full LIKE '%auto_statistics_types = {value}%'"
        )
    };
    let clickhouse = clickhouse();
    clickhouse
        .execute(
            &format!(
                "ALTER TABLE {database}.observation_events RESET SETTING auto_statistics_types"
            ),
            &[],
        )
        .await
        .unwrap();
    assert_eq!(count(&setting("")).await, 0, "the setting is gone");
    let repaired = runner(&database, LockSettings::default())
        .migrate()
        .await
        .unwrap();
    assert!(repaired.applied.is_empty() && repaired.deduplication_set.is_empty());
    assert_eq!(repaired.statistics_off, statistics::TABLES);
    assert_eq!(count(&setting("\\'\\'")).await, 1);

    clickhouse
        .execute(
            &format!(
                "ALTER TABLE {database}.observation_events \
                 MODIFY SETTING auto_statistics_types = 'minmax'"
            ),
            &[],
        )
        .await
        .unwrap();
    let kept = runner(&database, LockSettings::default())
        .migrate()
        .await
        .unwrap();
    assert!(kept.statistics_off.is_empty());
    assert_eq!(
        count(&setting("\\'minmax\\'")).await,
        1,
        "the operator's choice stays"
    );
    assert_eq!(objects(&database).await, AT_HEAD, "no lock left behind");
    drop_database(&database).await;
}

/// Whether the server builds automatic statistics: ClickHouse 25.8 has none, and no setting.
async fn builds_statistics() -> bool {
    count(
        "SELECT count() AS n FROM system.merge_tree_settings WHERE name = 'auto_statistics_types'",
    )
    .await
        > 0
}

/// Whether `observation_events` names the statistics setting, and whether it's empty.
async fn statistics_setting(database: &str) -> (bool, bool) {
    let named = count(&format!(
        "SELECT count() AS n FROM system.tables WHERE database = '{database}' \
         AND name = 'observation_events' AND engine_full LIKE '%auto_statistics_types%'"
    ))
    .await;
    let empty = count(&format!(
        "SELECT count() AS n FROM system.tables WHERE database = '{database}' \
         AND name = 'observation_events' AND engine_full LIKE '%auto_statistics_types = \\'\\'%'"
    ))
    .await;
    (named == 1, empty == 1)
}

/// An at-head database whose `observation_events` builds automatic statistics again.
async fn at_head_with_statistics(name: &str) -> Option<String> {
    let database = fresh(name).await;
    runner(&database, LockSettings::default())
        .migrate()
        .await
        .unwrap();
    if !builds_statistics().await {
        drop_database(&database).await;
        return None;
    }
    clickhouse()
        .execute(
            &format!(
                "ALTER TABLE {database}.observation_events RESET SETTING auto_statistics_types"
            ),
            &[],
        )
        .await
        .unwrap();
    assert_eq!(statistics_setting(&database).await, (false, false));
    Some(database)
}

/// A login that may do everything in `database` except change `observation_events`' settings:
/// ClickHouse refuses the statistics change, and the run still finishes. It reports the table as
/// kept, leaves the setting and the ledger as they were and releases the lock; so does the next.
/// With the grant back, the same login's next run switches the statistics off and the one after
/// changes nothing.
#[tokio::test]
#[ignore]
async fn a_refused_statistics_change_keeps_them_on_and_the_run_finishes() {
    let Some(database) = at_head_with_statistics("statistics_refused").await else {
        return;
    };
    let clickhouse = clickhouse();
    let user = format!("{database}_login");
    for statement in [
        format!("DROP USER IF EXISTS {user}"),
        format!("CREATE USER {user} IDENTIFIED WITH no_password"),
        format!("GRANT ALL ON {database}.* TO {user}"),
        format!("REVOKE ALTER MODIFY SETTING ON {database}.observation_events FROM {user}"),
    ] {
        clickhouse.execute(&statement, &[]).await.unwrap();
    }
    let recorded = records(&database).await;
    let login = || {
        Runner::new(Config {
            connection: Connection {
                user: user.clone(),
                password: String::new(),
                ..connection()
            },
            database: database.clone(),
            lock: LockSettings::default(),
        })
        .unwrap()
    };
    for _ in 0..2 {
        let refused = login().migrate().await.unwrap();
        assert!(refused.applied.is_empty() && refused.statistics_off.is_empty());
        assert_eq!(refused.statistics_kept, statistics::TABLES);
        assert_eq!(statistics_setting(&database).await, (false, false));
    }
    assert_eq!(
        records(&database).await,
        recorded,
        "the ledger is unchanged"
    );
    assert_eq!(
        lock::holder(&clickhouse, &database).await.unwrap(),
        None,
        "no lock left behind"
    );

    clickhouse
        .execute(
            &format!("GRANT ALTER MODIFY SETTING ON {database}.observation_events TO {user}"),
            &[],
        )
        .await
        .unwrap();
    let repaired = login().migrate().await.unwrap();
    assert_eq!(repaired.statistics_off, statistics::TABLES);
    assert_eq!(statistics_setting(&database).await, (true, true));
    let again = login().migrate().await.unwrap();
    assert!(again.applied.is_empty() && again.statistics_off.is_empty());
    assert!(again.statistics_kept.is_empty());
    assert_eq!(objects(&database).await, AT_HEAD);
    clickhouse
        .execute(&format!("DROP USER {user}"), &[])
        .await
        .unwrap();
    drop_database(&database).await;
}

/// A run asked to stop at the statistics step sends no `ALTER`, returns `Stopped` and releases
/// the lock; the next run switches the statistics off.
#[tokio::test]
#[ignore]
async fn a_run_asked_to_stop_at_the_statistics_step_changes_nothing() {
    let Some(database) = at_head_with_statistics("statistics_stopped").await else {
        return;
    };
    let asked = std::sync::atomic::AtomicUsize::new(0);
    let stopped = || {
        asked.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        true
    };
    assert!(matches!(
        runner(&database, LockSettings::default())
            .migrate_unless(&stopped)
            .await,
        Err(MigrateError::Stopped)
    ));
    assert_eq!(
        asked.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "asked once, before the statistics statement"
    );
    assert_eq!(statistics_setting(&database).await, (false, false));
    assert_eq!(
        lock::holder(&clickhouse(), &database).await.unwrap(),
        None,
        "no lock left behind"
    );
    let report = runner(&database, LockSettings::default())
        .migrate()
        .await
        .unwrap();
    assert_eq!(report.statistics_off, statistics::TABLES);
    assert_eq!(statistics_setting(&database).await, (true, true));
    assert_eq!(objects(&database).await, AT_HEAD);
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
    let reports = [a.unwrap(), b.unwrap(), c.unwrap()];
    let applied: Vec<usize> = reports.iter().map(|report| report.applied.len()).collect();
    assert_eq!(
        applied.iter().sum::<usize>(),
        every_migration().len(),
        "each migration was applied once, by one of them: {applied:?}"
    );
    assert_eq!(records(&database).await, every_migration().len() as u64);
    assert_eq!(objects(&database).await, AT_HEAD);
    let statistics = builds_statistics().await;
    statistics_switched_off_together(&database, &reports, statistics).await;

    // At the head, with rows stored and the statistics setting reset, each of three runners
    // finds the setting unset, and a stand-in holds each one's change until all three have sent
    // theirs: the three changes reach ClickHouse together, outside the lock.
    if statistics {
        clickhouse()
            .execute(
                &format!(
                    "INSERT INTO {database}.observation_events (ServiceName, EncodingId, Timestamp) \
                     VALUES ('checkout', 1, now64(9)), ('checkout', 2, now64(9)), \
                     ('billing', 1, now64(9))"
                ),
                &[],
            )
            .await
            .unwrap();
        let reset = format!(
            "ALTER TABLE {database}.observation_events RESET SETTING auto_statistics_types"
        );
        clickhouse().execute(&reset, &[]).await.unwrap();
        let barrier = statistics_barrier(3, statistics::WAIT / 2).await;
        let (a, b, c) = (
            runner_through(&barrier.endpoint, &database),
            runner_through(&barrier.endpoint, &database),
            runner_through(&barrier.endpoint, &database),
        );
        let started = Instant::now();
        let (a, b, c) = tokio::join!(a.migrate(), b.migrate(), c.migrate());
        let elapsed = started.elapsed();
        let reports = [a.unwrap(), b.unwrap(), c.unwrap()];
        assert_eq!(barrier.seen.load(Ordering::SeqCst), 3, "{reports:?}");
        assert_eq!(
            barrier.together.load(Ordering::SeqCst),
            3,
            "the three changes were held until all three had been sent"
        );
        assert!(elapsed < statistics::WAIT, "{elapsed:?}");
        for report in &reports {
            assert!(report.applied.is_empty(), "{report:?}");
            assert_eq!(report.statistics_off, statistics::TABLES, "{report:?}");
        }
        statistics_switched_off_together(&database, &reports, true).await;
        assert_eq!(events(&database).await, 3);

        // An operator's explicit choice is left alone by all three.
        clickhouse()
            .execute(
                &format!(
                    "ALTER TABLE {database}.observation_events \
                     MODIFY SETTING auto_statistics_types = 'minmax'"
                ),
                &[],
            )
            .await
            .unwrap();
        let barrier = statistics_barrier(3, statistics::WAIT / 2).await;
        let (a, b, c) = (
            runner_through(&barrier.endpoint, &database),
            runner_through(&barrier.endpoint, &database),
            runner_through(&barrier.endpoint, &database),
        );
        let (a, b, c) = tokio::join!(a.migrate(), b.migrate(), c.migrate());
        for report in [a.unwrap(), b.unwrap(), c.unwrap()] {
            assert!(report.statistics_off.is_empty() && report.statistics_kept.is_empty());
        }
        assert_eq!(barrier.seen.load(Ordering::SeqCst), 0, "no change was sent");
        assert_eq!(statistics_setting(&database).await, (true, false));
        assert_eq!(events(&database).await, 3);
    }
    assert_eq!(records(&database).await, every_migration().len() as u64);
    assert_eq!(
        lock::holder(&clickhouse(), &database).await.unwrap(),
        None,
        "no lock left behind"
    );
    drop_database(&database).await;
}

/// What runners started together report about automatic statistics: none fails, each that
/// switched them off names exactly [`statistics::TABLES`], at least one did where the server
/// builds them (and none where it doesn't), the table ends with `''`, and a later run has nothing
/// to change.
async fn statistics_switched_off_together(database: &str, reports: &[Report], statistics: bool) {
    for report in reports {
        assert!(report.statistics_kept.is_empty(), "{report:?}");
        assert!(
            report.statistics_off.is_empty() || report.statistics_off == statistics::TABLES,
            "{report:?}"
        );
    }
    let switched = reports
        .iter()
        .filter(|report| !report.statistics_off.is_empty())
        .count();
    if statistics {
        assert!(switched >= 1, "{reports:?}");
        assert_eq!(statistics_setting(database).await, (true, true));
    } else {
        assert_eq!(switched, 0, "{reports:?}");
    }
    let later = runner(database, LockSettings::default())
        .migrate()
        .await
        .unwrap();
    assert!(later.statistics_off.is_empty() && later.statistics_kept.is_empty());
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
        let (before, tail): (Vec<_>, Vec<_>) = struct_telemetry::migrations::all()
            .into_iter()
            .partition(|m| m.version < 42);
        assert_eq!(
            tail.iter().map(ToString::to_string).collect::<Vec<_>>(),
            ["0042_observation_tail_fields"]
        );
        // The schema through 0041, recorded as the runner records it.
        let ledger = format!(
            "CREATE TABLE IF NOT EXISTS {database}.struct_migrations (version UInt32, name String, \
             checksum String, applied_at DateTime64(3, 'UTC') DEFAULT now64(3), applied_by String) \
             ENGINE = MergeTree ORDER BY version"
        );
        for statement in [format!("CREATE DATABASE {database}"), ledger] {
            clickhouse.execute(&statement, &[]).await.unwrap();
        }
        for migration in &before {
            for statement in migration.statements(&database) {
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
            let first = &tail[0].statements(&database)[0];
            assert!(first.contains("ALTER TABLE") && first.contains("observation_events"));
            clickhouse.execute(first, &[]).await.unwrap();
        }
        let report = runner(&database, LockSettings::default())
            .migrate()
            .await
            .unwrap();
        assert_eq!(report.applied, ["0042_observation_tail_fields"]);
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
