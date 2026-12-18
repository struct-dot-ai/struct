//! The Struct server: one binary that brings its databases to head and runs Struct's roles in
//! one process.
//!
//! - [`cli`]: the command line, a role or `migrate`.
//! - [`config`]: the settings, from the environment, checked before anything runs.
//! - [`stores`]: PostgreSQL and ClickHouse brought to head, safely when copies start together.
//! - [`server`]: the roles started in order, the listeners, and the ordered stop.
//! - The roles: [`api`], [`ingest`] with the Observation consumer on its queue
//!   ([`observations`]), and the [`evaluator`].
//! - [`kafka`]: the operator's Kafka, when one is set: its topics and ingest's producer.
//! - [`keys`]: ingest's key check over the API's key store. [`definitions`]: the encoding
//!   definitions compact Observation batches decode against, from PostgreSQL. [`readiness`]:
//!   `/readyz` and `/healthz`. [`logging`]: lines that name their role and never hold a key.
//! - [`metrics`]: where the server writes metric points of its own, where ingest hands telemetry on.
//! - [`web`]: the web app's build, served beside the API.

pub mod api;
pub mod cli;
pub mod config;
pub mod definitions;
pub mod evaluator;
pub mod ingest;
pub mod kafka;
pub mod keys;
pub mod logging;
pub mod machine;
pub mod metrics;
pub mod observations;
pub mod readiness;
pub mod scrape;
pub mod server;
pub mod slack;
pub mod stores;
pub mod synthetic;
pub mod web;

#[cfg(test)]
mod tests {
    /// One installation's monitor lines and texts name no share of the tables: the evaluator this
    /// server starts keeps the monitor crates' default words.
    #[test]
    fn one_installation_names_no_shares() {
        let settings = struct_evaluator::Settings::from_vars(|name| {
            (name == "STRUCT_POSTGRES_URL").then(|| "postgresql://struct@db/struct".to_string())
        })
        .unwrap();
        assert_eq!(
            struct_evaluator::config(&settings).words,
            struct_monitors::words::Words::default()
        );
    }
}
