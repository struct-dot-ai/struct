//! PostgreSQL for one Struct installation.
//!
//! The installation's tables live in one schema, named in configuration. [`migrate`] brings that
//! schema to the migrations this build carries (`migrations/`, embedded when the crate compiles)
//! and is meant to run at every start. See the README for the tables and how to add a migration.
//!
//! Everything here works through PgBouncer in transaction mode as well as directly: each statement
//! runs inside an explicit transaction, statements with parameters are unnamed, and every setting
//! and lock belongs to a transaction, so nothing stays behind on a pooled server connection.

#![forbid(unsafe_code)]

#[cfg(feature = "api")]
pub mod accounts;
#[cfg(feature = "band-training")]
pub mod band_training;
#[cfg(feature = "api")]
pub mod dashboards;
#[cfg(feature = "api")]
pub mod deployments;
#[cfg(feature = "api")]
pub mod evaluations;
#[cfg(feature = "api")]
pub mod keys;
#[cfg(feature = "api")]
pub mod metric_scrape;
mod migrate;
#[cfg(feature = "api")]
pub mod monitoring;
#[cfg(feature = "api")]
mod observation_catalog;
#[cfg(feature = "api")]
pub mod observations;
#[cfg(feature = "api")]
pub mod saved_queries;
mod schema;
#[cfg(feature = "api")]
pub mod slos;
#[cfg(feature = "api")]
pub mod synthetic;

use sqlx::postgres::PgConnectOptions;

#[cfg(feature = "api")]
pub use accounts::PgAccountStore;
#[cfg(feature = "band-training")]
pub use band_training::{
    BandTrainingStore, BandTrainingStoreError, PgBandTrainingStore, StoreFuture,
};
#[cfg(feature = "api")]
pub use deployments::PgDeploymentStore;
#[cfg(feature = "api")]
pub use evaluations::PgEvaluationStore;
#[cfg(feature = "api")]
pub use keys::PgKeyStore;
#[cfg(feature = "api")]
pub use metric_scrape::PgScrapeStore;
pub use migrate::{migrate, migrate_with, MigrateError, MigrateOptions, MigrationReport, MIGRATOR};
#[cfg(feature = "api")]
pub use monitoring::PgMonitorStore;
#[cfg(feature = "api")]
pub use observations::{InstallationTables, PgObservations, Surroundings};
pub use schema::{InvalidSchemaName, Schema};
#[cfg(feature = "api")]
pub use slos::{PgSloStore, SloTurns};
#[cfg(feature = "api")]
pub use synthetic::PgSyntheticStore;

/// Connection options for `url`, directly or through PgBouncer in transaction mode.
///
/// - No `extra_float_digits` startup parameter: PgBouncer refuses a startup parameter it does not
///   track, and PostgreSQL's default output is already exact.
/// - No statement cache: a named statement prepared on one server connection is unknown on the
///   next one PgBouncer hands out.
pub fn connect_options(url: &str) -> Result<PgConnectOptions, sqlx::Error> {
    Ok(url
        .parse::<PgConnectOptions>()?
        .extra_float_digits(None)
        .statement_cache_capacity(0))
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use sqlx::migrate::{Migration, MigrationType};

    use super::*;

    /// The migrations directory, read at test time, to hold the embedded set to the files.
    fn files() -> Vec<(String, String)> {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations");
        let mut files: Vec<(String, String)> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|entry| {
                let path = entry.unwrap().path();
                let name = path.file_name().unwrap().to_str().unwrap().to_string();
                (name, std::fs::read_to_string(&path).unwrap())
            })
            .collect();
        files.sort();
        files
    }

    #[test]
    fn migrations_are_numbered_up_from_one() {
        // Numbers go up, each work in its own range of them, so parallel changes never take the
        // same number; they need not be consecutive.
        let versions: Vec<i64> = MIGRATOR.iter().map(|m| m.version).collect();
        assert_eq!(versions.first(), Some(&1), "the first migration is 0001");
        assert!(
            versions.windows(2).all(|pair| pair[0] < pair[1]),
            "numbers go up: {versions:?}"
        );
    }

    #[test]
    fn every_file_is_a_simple_migration_named_by_its_number() {
        let files = files();
        assert_eq!(files.len(), MIGRATOR.iter().count());
        for ((name, text), migration) in files.iter().zip(MIGRATOR.iter()) {
            let expected = format!(
                "{:04}_{}.sql",
                migration.version,
                migration.description.replace(' ', "_")
            );
            assert_eq!(name, &expected, "file names are NNNN_lowercase_words.sql");
            assert!(
                migration
                    .description
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b' '),
                "{name}: describe it in lowercase words"
            );
            assert_eq!(
                migration.migration_type,
                MigrationType::Simple,
                "{name}: no down migrations"
            );
            assert!(
                !migration.no_tx,
                "{name}: every migration runs in the run's transaction"
            );
            assert_eq!(
                migration.sql.as_ref(),
                text.as_str(),
                "{name} is embedded as written"
            );
            // sqlx's checksum of the text, so the ledger means what sqlx's tools expect.
            let from_text = Migration::new(
                migration.version,
                migration.description.clone(),
                MigrationType::Simple,
                sqlx::SqlSafeStr::into_sql_str(sqlx::AssertSqlSafe(text.clone())),
                false,
            );
            assert_eq!(migration.checksum, from_text.checksum, "{name}");
        }
    }

    #[test]
    fn migrations_name_no_schema() {
        // The runner chooses the schema through search_path; a migration that named one would
        // put its objects somewhere else, or set search_path for everything after it.
        for (name, text) in files() {
            // The SQL alone: a comment may say how the runner works.
            let code: Vec<&str> = text
                .lines()
                .map(|line| line.split("--").next().unwrap_or_default())
                .collect();
            let code = code.join("\n").to_lowercase();
            for forbidden in ["search_path", "create schema", "public."] {
                assert!(!code.contains(forbidden), "{name} contains {forbidden:?}");
            }
        }
    }

    /// A server runs `migrate` on a spawned task, which needs its future to be `Send`. Compiling
    /// this is the test.
    #[allow(dead_code)]
    fn migrate_can_run_on_a_spawned_task(
        pool: &sqlx::PgPool,
        schema: &Schema,
        options: &MigrateOptions,
    ) {
        fn send<T: Send>(_: T) {}
        send(migrate(pool, schema, options));
    }

    #[test]
    fn connect_options_send_nothing_pgbouncer_refuses() {
        let options = connect_options("postgres://u:p@localhost:6432/db").unwrap();
        assert_eq!(options.get_database(), Some("db"));
        assert!(connect_options("not a url").is_err());
    }
}
