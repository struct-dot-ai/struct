//! The migrations against PostgreSQL itself. Every test is `#[ignore]`d: it needs
//! `STRUCT_STORE_TEST_ADMIN_URL`, a direct URL whose role may create databases, and reads
//! `STRUCT_STORE_TEST_URL`, what the runner connects through (PgBouncer in transaction mode for
//! that run; unset, the admin URL). Each test makes a database of its own and drops it when it
//! passes. README.md, "Tests that need PostgreSQL".

#[path = "common/postgres.rs"]
mod postgres;

use std::borrow::Cow;
use std::sync::Arc;
use std::time::{Duration, Instant};

use sqlx::migrate::{Migration, MigrationType};
use sqlx::postgres::{PgConnectOptions, PgPool, PgPoolOptions};
use sqlx::{Connection, Row};
use struct_store::{migrate, migrate_with, MigrateError, MigrateOptions, Schema, MIGRATOR};
use tokio::sync::Barrier;

use postgres::{admin_url, TestDb};

/// Every table the migrations make, besides sqlx's ledger.
const TABLES: &[&str] = &[
    "account_audit",
    "account_device_codes",
    "account_links",
    "account_sessions",
    "accounts",
    "dashboard_home",
    "dashboard_versions",
    "dashboards",
    "deployments",
    "explore_saved_queries",
    "ingest_key_signing_secrets",
    "keys",
    "metric_scrape_endpoints",
    "monitor_anomaly_band_trainings",
    "monitor_anomaly_bands",
    "monitor_delivery",
    "monitor_evaluation_outcomes",
    "monitor_evaluator_jobs",
    "monitor_firings",
    "monitor_notifications",
    "monitor_row_cursors",
    "monitor_silences",
    "monitors",
    "notification_groups",
    "observation_artifacts",
    "observation_client_runtimes",
    "observation_definitions",
    "observation_drafts",
    "observation_encoding_versions",
    "observation_encodings",
    "observation_history_records",
    "observation_memberships",
    "observation_outbox",
    "observation_overlay_reservations",
    "observation_overlays",
    "observation_publications",
    "observation_read_grants",
    "observation_scopes",
    "observation_switch_changes",
    "observations",
    "settings",
    "slos",
    "synthetic_monitors",
];

fn all_versions() -> Vec<i64> {
    MIGRATOR.iter().map(|m| m.version).collect()
}

fn schema(name: &str) -> Schema {
    Schema::new(name).unwrap()
}

/// What only this suite asks of its database.
impl TestDb {
    /// Poll `condition`, a query returning one boolean, until it holds; panic after `within`.
    async fn wait_until(&self, condition: &str, within: Duration) {
        let started = Instant::now();
        loop {
            let holds: bool = sqlx::query_scalar(sqlx::AssertSqlSafe(condition))
                .fetch_one(&self.admin)
                .await
                .unwrap();
            if holds {
                return;
            }
            assert!(
                started.elapsed() < within,
                "still not true after {within:?}: {condition}"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    async fn tables(&self, schema: &str) -> Vec<String> {
        sqlx::query_scalar(
            "SELECT tablename::text FROM pg_tables WHERE schemaname = $1 ORDER BY tablename",
        )
        .bind(schema)
        .fetch_all(&self.admin)
        .await
        .unwrap()
    }

    /// The ledger: version, description, checksum, when it was installed.
    async fn ledger(&self, schema: &str) -> Vec<(i64, String, Vec<u8>, String)> {
        sqlx::query_as(sqlx::AssertSqlSafe(format!(
            "SELECT version, description, checksum, installed_on::text \
             FROM \"{schema}\"._sqlx_migrations ORDER BY version"
        )))
        .fetch_all(&self.admin)
        .await
        .unwrap()
    }

    /// Every object in the schema with its definition, as PostgreSQL prints it: enough to see that
    /// a run changed nothing.
    async fn catalog(&self, schema: &str) -> Vec<String> {
        sqlx::query_scalar(
            "SELECT format('%s %s %s', kind, name, definition) FROM ( \
               SELECT 'column' AS kind, c.relname || '.' || a.attname AS name, \
                      format_type(a.atttypid, a.atttypmod) || ' ' || a.attnotnull || ' ' || \
                      coalesce(pg_get_expr(d.adbin, d.adrelid), '') || ' ' || a.attnum AS definition \
               FROM pg_attribute a JOIN pg_class c ON c.oid = a.attrelid \
               LEFT JOIN pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum \
               WHERE c.relnamespace = $1::regnamespace AND c.relkind = 'r' \
                 AND a.attnum > 0 AND NOT a.attisdropped \
               UNION ALL \
               SELECT 'constraint', c.relname || '.' || con.conname, pg_get_constraintdef(con.oid) \
               FROM pg_constraint con JOIN pg_class c ON c.oid = con.conrelid \
               WHERE c.relnamespace = $1::regnamespace \
               UNION ALL \
               SELECT 'index', i.relname, pg_get_indexdef(i.oid) \
               FROM pg_index x JOIN pg_class i ON i.oid = x.indexrelid \
               WHERE i.relnamespace = $1::regnamespace \
               UNION ALL \
               SELECT 'trigger', t.tgname, pg_get_triggerdef(t.oid) \
               FROM pg_trigger t JOIN pg_class c ON c.oid = t.tgrelid \
               WHERE c.relnamespace = $1::regnamespace AND NOT t.tgisinternal \
               UNION ALL \
               SELECT 'function', p.proname, pg_get_functiondef(p.oid) \
               FROM pg_proc p WHERE p.pronamespace = $1::regnamespace \
             ) AS objects ORDER BY 1",
        )
        .bind(schema)
        .fetch_all(&self.admin)
        .await
        .unwrap()
    }
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, \"Tests that need PostgreSQL\""]
async fn an_empty_database_reaches_the_last_migration() {
    let db = TestDb::create("store_empty").await;
    let pool = db.runner_pool(2).await;
    let report = migrate(&pool, &schema("struct"), &MigrateOptions::default())
        .await
        .unwrap();
    assert_eq!(report.applied, all_versions());
    assert_eq!(report.already_applied, 0);
    assert!(report.newer.is_empty());

    let mut expected: Vec<String> = TABLES.iter().map(|t| t.to_string()).collect();
    expected.push("_sqlx_migrations".to_string());
    expected.sort();
    assert_eq!(db.tables("struct").await, expected);
    assert!(
        db.tables("public").await.is_empty(),
        "nothing lands in public"
    );

    let ledger = db.ledger("struct").await;
    let embedded: Vec<(i64, String, Vec<u8>)> = MIGRATOR
        .iter()
        .map(|m| (m.version, m.description.to_string(), m.checksum.to_vec()))
        .collect();
    let recorded: Vec<(i64, String, Vec<u8>)> = ledger
        .into_iter()
        .map(|(version, description, checksum, _)| (version, description, checksum))
        .collect();
    assert_eq!(recorded, embedded);

    // The evaluator's cleanup job is due, so its first claim finds a row.
    let due: bool = sqlx::query_scalar(
        "SELECT next_run_at <= now() FROM struct.monitor_evaluator_jobs WHERE name = 'cleanup_stale_firings'",
    )
    .fetch_one(&db.admin)
    .await
    .unwrap();
    assert!(due);
    pool.close().await;
    db.finish().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, \"Tests that need PostgreSQL\""]
async fn a_second_start_changes_nothing() {
    let db = TestDb::create("store_again").await;
    let pool = db.runner_pool(2).await;
    let options = MigrateOptions::default();
    migrate(&pool, &schema("struct"), &options).await.unwrap();
    let catalog = db.catalog("struct").await;
    let ledger = db.ledger("struct").await;
    let jobs: Vec<String> = sqlx::query_scalar(
        "SELECT name || ' ' || next_run_at::text || ' ' || updated_at::text FROM struct.monitor_evaluator_jobs",
    )
    .fetch_all(&db.admin)
    .await
    .unwrap();

    let report = migrate(&pool, &schema("struct"), &options).await.unwrap();
    assert!(report.applied.is_empty());
    assert_eq!(report.already_applied, MIGRATOR.iter().count());
    assert_eq!(db.catalog("struct").await, catalog);
    assert_eq!(db.ledger("struct").await, ledger);
    let jobs_after: Vec<String> = sqlx::query_scalar(
        "SELECT name || ' ' || next_run_at::text || ' ' || updated_at::text FROM struct.monitor_evaluator_jobs",
    )
    .fetch_all(&db.admin)
    .await
    .unwrap();
    assert_eq!(jobs_after, jobs);
    pool.close().await;
    db.finish().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, \"Tests that need PostgreSQL\""]
async fn starts_at_the_same_time_do_not_race() {
    const STARTS: usize = 8;
    let db = TestDb::create("store_race").await;
    let barrier = Arc::new(Barrier::new(STARTS));
    let mut starts = Vec::new();
    for _ in 0..STARTS {
        // Each start is a process of its own: its own pool, connected before the race begins.
        let pool = db.runner_pool(1).await;
        let barrier = barrier.clone();
        starts.push(tokio::spawn(async move {
            barrier.wait().await;
            let report = migrate(&pool, &schema("struct"), &MigrateOptions::default()).await;
            pool.close().await;
            report
        }));
    }
    let mut applied_by = 0;
    for start in starts {
        let report = start.await.unwrap().unwrap();
        if report.applied.is_empty() {
            assert_eq!(report.already_applied, MIGRATOR.iter().count());
        } else {
            assert_eq!(report.applied, all_versions());
            applied_by += 1;
        }
    }
    assert_eq!(applied_by, 1, "exactly one start applies the migrations");
    assert_eq!(db.ledger("struct").await.len(), MIGRATOR.iter().count());
    db.finish().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, \"Tests that need PostgreSQL\""]
async fn installations_in_two_schemas_are_independent() {
    let db = TestDb::create("store_two").await;
    let (one, two) = (db.runner_pool(1).await, db.runner_pool(1).await);
    let options = MigrateOptions::default();
    let (first, second) = (schema("first"), schema("second"));
    let (a, b) = tokio::join!(
        migrate(&one, &first, &options),
        migrate(&two, &second, &options)
    );
    assert_eq!(a.unwrap().applied, all_versions());
    assert_eq!(b.unwrap().applied, all_versions());
    assert_eq!(db.tables("first").await, db.tables("second").await);
    sqlx::query("INSERT INTO first.settings (name, value) VALUES ('x', '1')")
        .execute(&db.admin)
        .await
        .unwrap();
    let in_second: i64 = sqlx::query_scalar("SELECT count(*) FROM second.settings")
        .fetch_one(&db.admin)
        .await
        .unwrap();
    assert_eq!(in_second, 0);
    one.close().await;
    two.close().await;
    db.finish().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, \"Tests that need PostgreSQL\""]
async fn a_start_waits_for_another_process_then_gives_up() {
    let db = TestDb::create("store_wait").await;
    let pool = db.runner_pool(1).await;
    // Another process holds the schema's migration lock in an open transaction.
    let mut other = db.admin.begin().await.unwrap();
    sqlx::query(
        "SELECT pg_advisory_xact_lock(hashtextextended('struct-store migrations struct', 0))",
    )
    .execute(&mut *other)
    .await
    .unwrap();
    let options = MigrateOptions {
        lock_wait: Duration::from_millis(600),
        ..MigrateOptions::default()
    };
    match migrate(&pool, &schema("struct"), &options).await {
        Err(MigrateError::LockWait { schema, waited }) => {
            assert_eq!(schema, "struct");
            assert!(waited >= Duration::from_millis(600));
        }
        other => panic!("{other:?}"),
    }
    assert!(db.tables("struct").await.is_empty());
    // Another schema's lock is another key.
    migrate(&pool, &schema("elsewhere"), &options)
        .await
        .unwrap();
    other.rollback().await.unwrap();
    let report = migrate(&pool, &schema("struct"), &options).await.unwrap();
    assert_eq!(report.applied, all_versions());
    pool.close().await;
    db.finish().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, \"Tests that need PostgreSQL\""]
async fn a_failing_migration_keeps_nothing_of_the_run() {
    let db = TestDb::create("store_fail").await;
    let pool = db.runner_pool(1).await;
    let migrations = vec![
        Migration::new(
            1,
            Cow::Borrowed("first"),
            MigrationType::Simple,
            sqlx::SqlSafeStr::into_sql_str("CREATE TABLE first (x int);"),
            false,
        ),
        Migration::new(
            2,
            Cow::Borrowed("broken"),
            MigrationType::Simple,
            sqlx::SqlSafeStr::into_sql_str("CREATE TABLE second (x no_such_type);"),
            false,
        ),
    ];
    match migrate_with(
        &pool,
        &schema("struct"),
        &MigrateOptions::default(),
        &migrations,
    )
    .await
    {
        Err(MigrateError::Failed {
            version,
            description,
            ..
        }) => assert_eq!((version, description.as_str()), (2, "broken")),
        other => panic!("{other:?}"),
    }
    let schemas: i64 =
        sqlx::query_scalar("SELECT count(*) FROM pg_namespace WHERE nspname = 'struct'")
            .fetch_one(&db.admin)
            .await
            .unwrap();
    assert_eq!(schemas, 0, "not even the schema it created is kept");
    pool.close().await;
    db.finish().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, \"Tests that need PostgreSQL\""]
async fn a_newer_or_changed_database_is_refused() {
    let db = TestDb::create("store_newer").await;
    let pool = db.runner_pool(1).await;
    let options = MigrateOptions::default();
    migrate(&pool, &schema("struct"), &options).await.unwrap();
    let next = MIGRATOR.iter().map(|m| m.version).max().unwrap_or(0) + 1;
    sqlx::query(
        "INSERT INTO struct._sqlx_migrations (version, description, success, checksum, execution_time) \
         VALUES ($1, 'from a newer build', true, '\\x00', 0)",
    )
    .bind(next)
    .execute(&db.admin)
    .await
    .unwrap();
    match migrate(&pool, &schema("struct"), &options).await {
        Err(MigrateError::DatabaseIsNewer { versions }) => assert_eq!(versions, vec![next]),
        other => panic!("{other:?}"),
    }
    let allowed = MigrateOptions {
        allow_newer_database: true,
        ..MigrateOptions::default()
    };
    let report = migrate(&pool, &schema("struct"), &allowed).await.unwrap();
    assert!(report.applied.is_empty());
    assert_eq!(report.newer, vec![next]);

    sqlx::query("UPDATE struct._sqlx_migrations SET checksum = '\\x00' WHERE version = 1")
        .execute(&db.admin)
        .await
        .unwrap();
    match migrate(&pool, &schema("struct"), &allowed).await {
        Err(MigrateError::Changed { version }) => assert_eq!(version, 1),
        other => panic!("{other:?}"),
    }
    pool.close().await;
    db.finish().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, \"Tests that need PostgreSQL\""]
async fn a_role_that_may_not_create_schemas_uses_one_made_for_it_and_a_reader_can_start() {
    // Direct only: the role is not one PgBouncer knows.
    let db = TestDb::create("store_role").await;
    let role = format!("{}_owner", db.name);
    for statement in [
        format!("CREATE ROLE \"{role}\" LOGIN PASSWORD 'owner-password'"),
        format!("REVOKE CREATE ON DATABASE \"{}\" FROM PUBLIC", db.name),
    ] {
        sqlx::query(sqlx::AssertSqlSafe(statement))
            .execute(&db.admin)
            .await
            .unwrap();
    }
    let options: PgConnectOptions = admin_url().parse().unwrap();
    let as_owner = options
        .database(&db.name)
        .username(&role)
        .password("owner-password");
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .connect_with(as_owner)
        .await
        .unwrap();
    // No schema yet, and the role may not make one.
    match migrate(&pool, &schema("owned"), &MigrateOptions::default()).await {
        Err(MigrateError::Database(error)) => {
            assert!(error.to_string().contains("permission denied"), "{error}")
        }
        other => panic!("{other:?}"),
    }
    sqlx::query(sqlx::AssertSqlSafe(format!(
        "CREATE SCHEMA owned AUTHORIZATION \"{role}\""
    )))
    .execute(&db.admin)
    .await
    .unwrap();
    let report = migrate(&pool, &schema("owned"), &MigrateOptions::default())
        .await
        .unwrap();
    assert_eq!(report.applied, all_versions());
    pool.close().await;

    // A start with nothing to apply creates nothing, so a role that may only read the ledger can
    // make it.
    let reader = format!("{}_reader", db.name);
    for statement in [
        format!("CREATE ROLE \"{reader}\" LOGIN PASSWORD 'reader-password'"),
        format!("GRANT USAGE ON SCHEMA owned TO \"{reader}\""),
        format!("GRANT SELECT ON owned._sqlx_migrations TO \"{reader}\""),
    ] {
        sqlx::query(sqlx::AssertSqlSafe(statement))
            .execute(&db.admin)
            .await
            .unwrap();
    }
    let as_reader = admin_url()
        .parse::<PgConnectOptions>()
        .unwrap()
        .database(&db.name)
        .username(&reader)
        .password("reader-password");
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .connect_with(as_reader)
        .await
        .unwrap();
    let report = migrate(&pool, &schema("owned"), &MigrateOptions::default())
        .await
        .unwrap();
    assert!(report.applied.is_empty());
    assert_eq!(report.already_applied, all_versions().len());
    pool.close().await;

    db.finish().await;
    let options: PgConnectOptions = admin_url().parse().unwrap();
    let mut server = sqlx::PgConnection::connect_with(&options).await.unwrap();
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "DROP ROLE \"{role}\", \"{reader}\""
    )))
    .execute(&mut server)
    .await
    .unwrap();
    server.close().await.unwrap();
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, \"Tests that need PostgreSQL\""]
async fn a_definition_change_stamps_a_new_evaluation_revision() {
    let db = TestDb::create("store_revision").await;
    let pool = db.runner_pool(1).await;
    migrate(&pool, &schema("struct"), &MigrateOptions::default())
        .await
        .unwrap();
    sqlx::raw_sql(
        "INSERT INTO struct.monitors (id, name, source_type, source_config, evaluation_window_seconds, \
           cadence_seconds, threshold, next_eval_at, group_by_keys) \
         VALUES ('m1', 'errors', 'condition', '{}', 300, 60, '{\"op\": \">\", \"value\": 1}', now(), '[\"a\", \"b\"]')",
    )
    .execute(&db.admin)
    .await
    .unwrap();
    async fn revision(admin: &PgPool) -> Option<String> {
        sqlx::query_scalar("SELECT evaluation_revision::text FROM struct.monitors WHERE id = 'm1'")
            .fetch_one(admin)
            .await
            .unwrap()
    }
    assert_eq!(
        revision(&db.admin).await,
        None,
        "a new monitor has none until its definition changes"
    );
    for (change, stamps) in [
        ("threshold = '{\"op\": \">\", \"value\": 2}'", true),
        ("name = 'renamed', severity = 'critical'", false),
        ("group_by_keys = '[\"b\", \"a\"]'", false),
        ("group_by_keys = '[\"a\", \"b\", \"c\"]'", true),
        ("cadence_seconds = 60", false),
        ("enabled = false", true),
        ("deleted_at = now()", true),
    ] {
        let before = revision(&db.admin).await;
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "UPDATE struct.monitors SET {change} WHERE id = 'm1'"
        )))
        .execute(&db.admin)
        .await
        .unwrap();
        let after = revision(&db.admin).await;
        assert_eq!(after != before, stamps, "{change}");
    }
    pool.close().await;
    db.finish().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, \"Tests that need PostgreSQL\""]
async fn one_administrator_key_and_one_encoding_version() {
    let db = TestDb::create("store_singletons").await;
    let pool = db.runner_pool(1).await;
    migrate(&pool, &schema("struct"), &MigrateOptions::default())
        .await
        .unwrap();
    let hash = |c: char| c.to_string().repeat(64);
    let admin_key = |id: &str, h: String| {
        format!(
            "INSERT INTO struct.keys (id, kind, name, prefix, key_hash) VALUES ('{id}', 'admin', 'Administrator', 'sk-admin', '{h}')"
        )
    };
    sqlx::raw_sql(sqlx::AssertSqlSafe(admin_key("k1", hash('a'))))
        .execute(&db.admin)
        .await
        .unwrap();
    let second = sqlx::raw_sql(sqlx::AssertSqlSafe(admin_key("k2", hash('b'))))
        .execute(&db.admin)
        .await
        .unwrap_err();
    assert!(second.to_string().contains("uq_keys_one_admin"), "{second}");
    // Replacing it is a delete and an insert in one transaction.
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "BEGIN; DELETE FROM struct.keys WHERE kind = 'admin'; {}; COMMIT;",
        admin_key("k2", hash('b'))
    )))
    .execute(&db.admin)
    .await
    .unwrap();
    for (statement, constraint) in [
        (
            "INSERT INTO struct.keys (id, kind, name, prefix, key_hash, scopes) VALUES ('k3', 'ingest', 'i', 'ik-', repeat('c', 64), '{monitors:read}')",
            "ck_keys_scopes",
        ),
        (
            "INSERT INTO struct.keys (id, kind, name, prefix, key_hash) VALUES ('k3', 'api', 'a', 'sk-', 'not-a-hash')",
            "ck_keys_key_hash",
        ),
        (
            "INSERT INTO struct.keys (id, kind, name, prefix, key_hash, expires_at) VALUES ('k3', 'admin', 'a', 'sk-', repeat('c', 64), now())",
            "ck_keys_admin_never_expires",
        ),
        (
            "INSERT INTO struct.keys (id, kind, name, prefix, key_hash, observation_reads_restricted) VALUES ('k3', 'api', 'a', 'sk-', repeat('c', 64), true)",
            "ck_keys_observation_reads",
        ),
    ] {
        let error = sqlx::raw_sql(statement)
            .execute(&db.admin)
            .await
            .unwrap_err();
        assert!(error.to_string().contains(constraint), "{error}");
    }
    // A grant goes with its key.
    sqlx::raw_sql(
        "INSERT INTO struct.keys (id, kind, name, prefix, key_hash, observation_reads_restricted) \
           VALUES ('k4', 'ingest', 'checkout', 'ik-', repeat('d', 64), true); \
         INSERT INTO struct.observation_read_grants (id, key_id, service_name, environment, created_by) \
           VALUES ('g1', 'k4', 'checkout', 'production', 'k2'); \
         DELETE FROM struct.keys WHERE id = 'k4';",
    )
    .execute(&db.admin)
    .await
    .unwrap();
    let grants: i64 = sqlx::query_scalar("SELECT count(*) FROM struct.observation_read_grants")
        .fetch_one(&db.admin)
        .await
        .unwrap();
    assert_eq!(grants, 0);

    // The encoding version is one row, counted up in place.
    let bump = "INSERT INTO struct.observation_encoding_versions AS v (version) VALUES (1) \
                ON CONFLICT ((true)) DO UPDATE SET version = v.version + 1, updated_at = now() \
                RETURNING version";
    let mut seen = Vec::new();
    for _ in 0..3 {
        let row = sqlx::query(bump).fetch_one(&db.admin).await.unwrap();
        seen.push(row.get::<i64, _>(0));
    }
    assert_eq!(seen, vec![1, 2, 3]);
    let second_row =
        sqlx::raw_sql("INSERT INTO struct.observation_encoding_versions (version) VALUES (9)")
            .execute(&db.admin)
            .await
            .unwrap_err();
    assert!(
        second_row
            .to_string()
            .contains("uq_observation_encoding_versions_one_row"),
        "{second_row}"
    );
    pool.close().await;
    db.finish().await;
}

/// Every migration this build carries, then `extra`, numbered after them.
fn with_more(extra: &[(&'static str, &'static str)]) -> Vec<Migration> {
    let mut migrations: Vec<Migration> = MIGRATOR.iter().cloned().collect();
    for (description, sql) in extra {
        let version = migrations.last().map_or(1, |last| last.version + 1);
        migrations.push(Migration::new(
            version,
            Cow::Borrowed(*description),
            MigrationType::Simple,
            sqlx::SqlSafeStr::into_sql_str(*sql),
            false,
        ));
    }
    migrations
}

const ONE_MONITOR: &str = "INSERT INTO struct.monitors (id, name, source_type, source_config, \
     evaluation_window_seconds, cadence_seconds, threshold, next_eval_at) \
     VALUES ('m1', 'errors', 'condition', '{}', 300, 60, '{}', now())";

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, \"Tests that need PostgreSQL\""]
async fn a_temporary_table_on_a_reused_connection_captures_nothing() {
    // Direct only: through PgBouncer a temporary table stays on whichever server connection made it.
    let db = TestDb::create("store_temp").await;
    let pool = db.direct_pool(1).await;
    let options = MigrateOptions::default();
    migrate(&pool, &schema("first"), &options).await.unwrap();
    // The pool's one connection keeps this table for the rest of its session.
    sqlx::raw_sql("CREATE TEMP TABLE monitors (LIKE first.monitors INCLUDING ALL)")
        .execute(&pool)
        .await
        .unwrap();
    let temporary =
        "SELECT count(*) FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace \
                     WHERE n.nspname LIKE 'pg_temp%'";
    let before: i64 = sqlx::query_scalar(temporary)
        .fetch_one(&db.admin)
        .await
        .unwrap();
    let report = migrate(&pool, &schema("second"), &options).await.unwrap();
    assert_eq!(report.applied, all_versions());
    // Every index, trigger, function and key of second's tables is second's: its catalog is
    // first's with the schema's name changed.
    let first: Vec<String> = db
        .catalog("first")
        .await
        .into_iter()
        .map(|line| line.replace("first.", "second."))
        .collect();
    assert_eq!(db.catalog("second").await, first);
    let after: i64 = sqlx::query_scalar(temporary)
        .fetch_one(&db.admin)
        .await
        .unwrap();
    assert_eq!(after, before, "nothing was added to the temporary table");
    pool.close().await;
    db.finish().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, \"Tests that need PostgreSQL\""]
async fn an_upgrade_applies_only_what_is_pending_and_keeps_the_rows() {
    let db = TestDb::create("store_upgrade").await;
    let pool = db.runner_pool(1).await;
    let options = MigrateOptions::default();
    let all: Vec<Migration> = MIGRATOR.iter().cloned().collect();
    let report = migrate_with(&pool, &schema("struct"), &options, &all[..3])
        .await
        .unwrap();
    assert_eq!(report.applied, all_versions()[..3].to_vec());
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
        "{ONE_MONITOR}; INSERT INTO struct.observation_scopes (id, service, environment, incarnation) \
         VALUES ('s1', 'checkout', 'production', 'i1')"
    )))
    .execute(&db.admin)
    .await
    .unwrap();
    let rows = "SELECT (SELECT string_agg(id || ' ' || name || ' ' || updated_at::text, ',') FROM struct.monitors) \
                || '|' || (SELECT string_agg(id || ' ' || service || ' ' || updated_at::text, ',') FROM struct.observation_scopes)";
    let before: String = sqlx::query_scalar(rows).fetch_one(&db.admin).await.unwrap();

    let report = migrate(&pool, &schema("struct"), &options).await.unwrap();
    assert_eq!(report.applied, all_versions()[3..].to_vec());
    assert_eq!(report.already_applied, 3);
    let after: String = sqlx::query_scalar(rows).fetch_one(&db.admin).await.unwrap();
    assert_eq!(after, before);
    pool.close().await;
    db.finish().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, \"Tests that need PostgreSQL\""]
async fn a_lock_held_past_lock_timeout_fails_the_run_and_changes_nothing() {
    let db = TestDb::create("store_lock_timeout").await;
    let pool = db.runner_pool(1).await;
    migrate(&pool, &schema("struct"), &MigrateOptions::default())
        .await
        .unwrap();
    sqlx::raw_sql(ONE_MONITOR).execute(&db.admin).await.unwrap();
    let migrations = with_more(&[(
        "snooze",
        "ALTER TABLE monitors ADD COLUMN snoozed_until timestamptz;",
    )]);
    let snooze = migrations.last().unwrap().version;
    // Another session reads monitors in an open transaction; ALTER TABLE has to wait for it.
    let mut reader = db.admin.begin().await.unwrap();
    sqlx::query("SELECT count(*) FROM struct.monitors")
        .execute(&mut *reader)
        .await
        .unwrap();
    let short = MigrateOptions {
        lock_timeout: Duration::from_millis(300),
        ..MigrateOptions::default()
    };
    match migrate_with(&pool, &schema("struct"), &short, &migrations).await {
        Err(MigrateError::Failed {
            version, source, ..
        }) => {
            assert_eq!(version, snooze);
            let code = source.as_database_error().and_then(|e| e.code());
            assert_eq!(code.as_deref(), Some("55P03"), "{source}");
        }
        other => panic!("{other:?}"),
    }
    let column: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM information_schema.columns \
         WHERE table_schema = 'struct' AND table_name = 'monitors' AND column_name = 'snoozed_until')",
    )
    .fetch_one(&db.admin)
    .await
    .unwrap();
    assert!(!column, "no column was added");
    let last: i64 = sqlx::query_scalar("SELECT max(version) FROM struct._sqlx_migrations")
        .fetch_one(&db.admin)
        .await
        .unwrap();
    assert_eq!(last, snooze - 1, "nothing was recorded");
    let monitors: i64 = sqlx::query_scalar("SELECT count(*) FROM struct.monitors")
        .fetch_one(&db.admin)
        .await
        .unwrap();
    assert_eq!(monitors, 1);

    reader.rollback().await.unwrap();
    let report = migrate_with(&pool, &schema("struct"), &short, &migrations)
        .await
        .unwrap();
    assert_eq!(report.applied, vec![snooze]);
    pool.close().await;
    db.finish().await;
}

#[tokio::test]
#[ignore = "needs PostgreSQL: README.md, \"Tests that need PostgreSQL\""]
async fn an_upgrade_cancelled_while_it_waits_rolls_back_and_frees_the_lock() {
    let db = TestDb::create("store_cancel").await;
    let pool = db.runner_pool(1).await;
    migrate(&pool, &schema("struct"), &MigrateOptions::default())
        .await
        .unwrap();
    sqlx::raw_sql(ONE_MONITOR).execute(&db.admin).await.unwrap();
    let migrations = with_more(&[
        ("extra", "CREATE TABLE extra (x int);"),
        (
            "snooze",
            "ALTER TABLE monitors ADD COLUMN snoozed_until timestamptz;",
        ),
    ]);
    let extra = migrations[migrations.len() - 2].version;
    let mut reader = db.admin.begin().await.unwrap();
    sqlx::query("SELECT count(*) FROM struct.monitors")
        .execute(&mut *reader)
        .await
        .unwrap();
    let lock_timeout = Duration::from_secs(2);
    let options = MigrateOptions {
        lock_timeout,
        ..MigrateOptions::default()
    };
    let run = {
        let (pool, migrations, options) = (pool.clone(), migrations.clone(), options.clone());
        tokio::spawn(
            async move { migrate_with(&pool, &schema("struct"), &options, &migrations).await },
        )
    };
    // The ALTER waits for the reader's lock, after `extra` was created in the same transaction.
    db.wait_until(
        "SELECT count(*) > 0 FROM pg_stat_activity WHERE datname = current_database() \
         AND wait_event_type = 'Lock' AND query LIKE 'ALTER TABLE monitors%'",
        Duration::from_secs(10),
    )
    .await;
    run.abort();
    assert!(run.await.unwrap_err().is_cancelled());
    let cancelled = Instant::now();
    // The abandoned statement ends at lock_timeout and its transaction rolls back, which ends the
    // migration lock and takes `extra` with it. sqlx rolls back as it returns the connection.
    let allowance = Duration::from_secs(5);
    db.wait_until(
        "SELECT count(*) = 0 FROM pg_locks WHERE locktype = 'advisory' \
         AND database = (SELECT oid FROM pg_database WHERE datname = current_database())",
        lock_timeout + allowance,
    )
    .await;
    assert!(cancelled.elapsed() <= lock_timeout + allowance);
    let kept: Option<String> = sqlx::query_scalar("SELECT to_regclass('struct.extra')::text")
        .fetch_one(&db.admin)
        .await
        .unwrap();
    assert_eq!(kept, None, "the cancelled run kept nothing");
    let last: i64 = sqlx::query_scalar("SELECT max(version) FROM struct._sqlx_migrations")
        .fetch_one(&db.admin)
        .await
        .unwrap();
    assert_eq!(last, extra - 1);

    reader.rollback().await.unwrap();
    // The same pool of one connection finishes the upgrade.
    let report = migrate_with(&pool, &schema("struct"), &options, &migrations)
        .await
        .unwrap();
    assert_eq!(report.applied, vec![extra, extra + 1]);
    pool.close().await;
    db.finish().await;
}
