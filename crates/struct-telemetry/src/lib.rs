//! Struct's telemetry tables in ClickHouse, and the runner that keeps a database at their head.
//!
//! The tables, views and refreshes are SQL files in `migrations/`, built into the binary and
//! applied in order. [`Runner::migrate`] brings an empty database to the head and upgrades an
//! existing one: it records each applied file in `struct_migrations`, holds a lock while it
//! changes anything so two processes starting together don't both apply a file, and can run again
//! after it stopped part-way. [`Runner::unlock`] frees a lock left by a process that died. It talks to ClickHouse over HTTP, so it works with one open-source
//! server or a hosted service. Over HTTPS it checks the server's certificate against the public
//! certificate authorities, and against private ones given as [`Authorities`]. The crate's README
//! describes the schema and how a migration is written.

pub mod authorities;
pub mod client;
pub mod dedup;
pub mod lock;
pub mod migrations;
mod runner;
pub mod statistics;

pub use authorities::{Authorities, CA_FILE_VARIABLE};
pub use client::{ClickHouse, Connection, Error, ProbeError, Summary, Unanswered};
pub use lock::{LockError, LockSettings};
pub use migrations::{Migration, PlanError};
pub use runner::{Config, MigrateError, Report, Runner, Status, STATE_TABLE};
