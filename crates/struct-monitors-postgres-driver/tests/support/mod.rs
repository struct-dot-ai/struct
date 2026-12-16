use sqlx::postgres::{PgConnectOptions, PgPool, PgPoolOptions};
use sqlx::Connection;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};
use struct_monitors::store::{CheckLifecycle, MonitorStore};
use struct_monitors_postgres::{connect_options, PgStore};
use struct_ql::Timestamp;

pub const SCHEMA: &str = "struct";

fn admin_url() -> String {
    std::env::var("MONITOR_STORE_TEST_ADMIN_URL")
        .expect("a disposable PostgreSQL instance for the store tests")
}

/// What the store connects through: PgBouncer when `MONITOR_STORE_TEST_URL` names one, else the
/// database directly.
fn store_url() -> String {
    std::env::var("MONITOR_STORE_TEST_URL").unwrap_or_else(|_| admin_url())
}

pub struct TestDb {
    pub name: String,
    /// Direct connections: loading rows, the clock, other actors.
    pub admin: PgPool,
    /// The store under test (through PgBouncer when configured).
    pub store: PgStore,
}

impl TestDb {
    pub async fn create(prefix: &str, store_connections: u32) -> TestDb {
        TestDb::create_with(prefix, store_connections, &[]).await
    }

    /// [`TestDb::create`], with `settings` set on the database (`ALTER DATABASE ... SET`) once its
    /// schema is in and before any of the test's sessions connect, so every session of theirs has them,
    /// through PgBouncer too.
    pub async fn create_with(
        prefix: &str,
        store_connections: u32,
        settings: &[(&str, &str)],
    ) -> TestDb {
        // The time alone isn't unique: two tests of one binary run at once, and two creating databases
        // with one prefix in the same microsecond once collided (`pg_database_datname_index`). The
        // process and a count within it are.
        static CREATED: AtomicU64 = AtomicU64::new(0);
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_micros();
        let count = CREATED.fetch_add(1, Ordering::Relaxed);
        let name = format!("{prefix}_{stamp}_{}_{count}", std::process::id());
        let options: PgConnectOptions = admin_url().parse().unwrap();
        let mut server = sqlx::PgConnection::connect_with(&options).await.unwrap();
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!("CREATE DATABASE \"{name}\"")))
            .execute(&mut server)
            .await
            .unwrap();
        // The server log (`%a`) tells the harness's statements from the store's.
        let options = options.database(&name).application_name("harness");

        let schema = struct_store::Schema::new(SCHEMA).unwrap();
        let pool = PgPoolOptions::new()
            .max_connections(1)
            .connect_with(options.clone())
            .await
            .unwrap();
        struct_store::migrate(&pool, &schema, &struct_store::MigrateOptions::default())
            .await
            .unwrap();
        sqlx::raw_sql("CREATE SCHEMA test_clock; CREATE TABLE test_clock.instant (id integer PRIMARY KEY CHECK(id = 1), at timestamptz NOT NULL)").execute(&pool).await.unwrap();
        for (function, volatility) in [
            ("clock_timestamp", "VOLATILE"),
            ("now", "STABLE"),
            ("statement_timestamp", "STABLE"),
            ("transaction_timestamp", "STABLE"),
        ] {
            sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
                "CREATE FUNCTION test_clock.{function}() RETURNS timestamptz LANGUAGE sql {volatility} AS \
                $$ SELECT coalesce((SELECT at FROM test_clock.instant WHERE id = 1), pg_catalog.{function}()) $$"
            ))).execute(&pool).await.unwrap();
        }
        pool.close().await;
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "ALTER DATABASE \"{name}\" SET search_path = test_clock, pg_catalog, public; \
             ALTER DATABASE \"{name}\" SET timezone = 'UTC'"
        )))
        .execute(&mut server)
        .await
        .unwrap();
        server.close().await.unwrap();
        for (setting, value) in settings {
            let mut session = sqlx::PgConnection::connect_with(&options).await.unwrap();
            sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
                "ALTER DATABASE \"{name}\" SET {setting} = '{value}'"
            )))
            .execute(&mut session)
            .await
            .unwrap();
            session.close().await.unwrap();
        }
        let admin = PgPoolOptions::new()
            .max_connections(6)
            .connect_with(options)
            .await
            .unwrap();
        let store_options = connect_options(&store_url())
            .unwrap()
            .database(&name)
            .application_name("monitor-store");
        let pool = PgPoolOptions::new()
            .max_connections(store_connections)
            .connect_with(store_options)
            .await
            .unwrap();
        let store = PgStore::open_installed(pool, SCHEMA).unwrap();
        assert_eq!(
            store.installation().check_lifecycle().await.unwrap(),
            CheckLifecycle::Active
        );
        TestDb { name, admin, store }
    }

    pub async fn finish(self) {
        let grace = std::time::Duration::from_secs(5);
        let _ = tokio::time::timeout(grace, self.store.pool().close()).await;
        let _ = tokio::time::timeout(grace, self.admin.close()).await;
        let options: PgConnectOptions = admin_url().parse().unwrap();
        let mut server = sqlx::PgConnection::connect_with(&options).await.unwrap();
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "DROP DATABASE IF EXISTS \"{}\" WITH (FORCE)",
            self.name
        )))
        .execute(&mut server)
        .await
        .unwrap();
        server.close().await.unwrap();
    }
    /// Run SQL on a direct connection, outside the store (another actor, or the harness).
    pub async fn exec(&self, sql: &str) {
        sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
            .execute(&self.admin)
            .await
            .unwrap_or_else(|e| panic!("{e}: {sql}"));
    }
}

pub fn t(text: &str) -> Timestamp {
    Timestamp::parse_iso(text).unwrap_or_else(|| panic!("not a time: {text}"))
}
