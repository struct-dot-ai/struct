//! Monitor evaluation for one installation.
//!
//! [`build`] opens the configured PostgreSQL schema once. The control statements,
//! checks and delivery sender use the same schema. The monitor loops come from
//! `struct-monitor-evaluator`.

#![forbid(unsafe_code)]

pub mod band_training;
#[path = "delivery/installed.rs"]
pub mod delivery;
#[path = "process/installed.rs"]
mod process;
pub mod settings;

#[cfg(test)]
mod saves;

pub use process::{
    build, build_with, config, run, run_until, senders, BuiltEvaluator, CardSources, CLEANUP_JOB,
};
pub use settings::Settings;
