//! The PostgreSQL database a suite's `#[ignore]`d test makes for itself (README.md, "Tests that need
//! PostgreSQL"): made on the server `STRUCT_STORE_TEST_ADMIN_URL` names, reached directly for looking
//! and for acting as another session, and as the server reaches it through the pools the store
//! uses, then dropped when the test passes. A suite includes this file
//! (`#[path = "common/postgres.rs"] mod postgres;`) and adds what only it needs to [`TestDb`].

// Each suite uses what it needs of this file.
#![allow(dead_code)]

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use sqlx::postgres::{PgConnectOptions, PgPool, PgPoolOptions};
use sqlx::Connection;
use struct_store::connect_options;

/// The server the tests make their databases on, reached directly as a role that may make them.
pub fn admin_url() -> String {
    std::env::var("STRUCT_STORE_TEST_ADMIN_URL").unwrap_or_else(|_| {
        panic!(
            "STRUCT_STORE_TEST_ADMIN_URL is not set: start a database with scripts/test-postgres.sh \
             (README.md, \"Tests that need PostgreSQL\")"
        )
    })
}

/// The server as the store reaches it: through PgBouncer in transaction mode when
/// `STRUCT_STORE_TEST_URL` names one (`scripts/test-postgres.sh up --pgbouncer`), else directly.
pub fn runner_url() -> String {
    std::env::var("STRUCT_STORE_TEST_URL").unwrap_or_else(|_| admin_url())
}

/// Microseconds since the epoch: what makes a test's database name its own.
pub fn stamp() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_micros()
}

/// A database of the test's own, `<prefix>_<stamp>`.
pub struct TestDb {
    pub name: String,
    /// Four direct connections, for looking and for acting as another session.
    pub admin: PgPool,
}

impl TestDb {
    pub async fn create(prefix: &str) -> TestDb {
        Self::create_with(prefix, "").await
    }

    /// The same, with `options` of `CREATE DATABASE`, such as a locale.
    pub async fn create_with(prefix: &str, options: &str) -> TestDb {
        let create = |name: &str| format!("CREATE DATABASE \"{name}\" {options}");
        let name = format!("{prefix}_{}", stamp());
        let options: PgConnectOptions = admin_url().parse().unwrap();
        let mut server = sqlx::PgConnection::connect_with(&options).await.unwrap();
        sqlx::raw_sql(sqlx::AssertSqlSafe(create(&name)))
            .execute(&mut server)
            .await
            .unwrap();
        server.close().await.unwrap();
        let admin = PgPoolOptions::new()
            .max_connections(4)
            .connect_with(options.database(&name))
            .await
            .unwrap();
        TestDb { name, admin }
    }

    /// A pool of `connections` the store uses, as the server reaches the database
    /// ([`runner_url`]), each connection waited for 30 seconds at most.
    pub async fn runner_pool(&self, connections: u32) -> PgPool {
        PgPoolOptions::new()
            .max_connections(connections)
            .acquire_timeout(Duration::from_secs(30))
            .connect_with(connect_options(&runner_url()).unwrap().database(&self.name))
            .await
            .unwrap()
    }

    /// A pool of `connections` direct connections, never through PgBouncer.
    pub async fn direct_pool(&self, connections: u32) -> PgPool {
        let options: PgConnectOptions = admin_url().parse().unwrap();
        PgPoolOptions::new()
            .max_connections(connections)
            .connect_with(options.database(&self.name))
            .await
            .unwrap()
    }

    /// Close the direct connections and drop the database, with any session still in it.
    pub async fn finish(self) {
        self.admin.close().await;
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
}
