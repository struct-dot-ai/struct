//! The control statements over one installation's PostgreSQL tables: [`PgControl`] over
//! the catalog the installation's store opened ([`InstalledControl`]), with the bindings, statement
//! runs and decoders for a single schema. There is no discovery cache or external review table.

#[path = "installed_bind.rs"]
pub mod bind;
#[path = "bound.rs"]
mod bound;
#[path = "installed_control.rs"]
mod control;
#[path = "exec.rs"]
pub mod exec;
#[path = "installed.rs"]
mod installed;
#[path = "value.rs"]
pub mod value;

pub use control::{
    claim_round_from_rows, claimed_deliveries, describe, health_from_rows, InstalledControl,
    PgControl,
};
