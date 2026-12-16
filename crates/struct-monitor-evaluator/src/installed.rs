//! The monitor evaluator for one installation. [`installation::Parts`] binds the check, delivery
//! and cleanup loops to the schema opened by [`postgres::InstalledControl`]. [`app`] supervises
//! them and owns readiness and shutdown. [`delivery::DeliverySender`] is supplied by the caller.

#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::todo,
        clippy::unimplemented,
        clippy::unreachable
    )
)]

#[path = "app/shared.rs"]
pub mod app;
pub mod backoff;
pub mod check;
pub mod check_loop;
pub mod clickhouse;
pub mod clock;
pub mod config;
pub mod console;
pub mod cost;
#[path = "delivery/shared.rs"]
pub mod delivery;
pub mod delivery_loop;
pub mod event;
pub mod health;
#[path = "heartbeats/installed.rs"]
pub mod heartbeats;
pub mod housekeeping;
pub mod in_flight;
#[path = "installation/installed.rs"]
pub mod installation;
#[path = "join/installed.rs"]
pub mod join;
pub mod lag;
pub mod logline;
#[path = "model/shared.rs"]
pub mod model;
pub mod parser_memory;
pub mod poll_progress;
pub mod polled_metrics;
#[path = "postgres/installed_mod.rs"]
pub mod postgres;
pub mod readiness;
#[path = "repository/shared.rs"]
pub mod repository;
pub mod settings;
pub mod signals;
pub mod timing;
pub mod tls;
pub mod watermark;

#[cfg(test)]
mod fakes;
