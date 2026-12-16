#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(
        clippy::expect_used,
        clippy::indexing_slicing,
        clippy::panic,
        clippy::todo,
        clippy::unimplemented,
        clippy::unreachable,
        clippy::unwrap_used
    )
)]

mod codec;
mod errors;
#[path = "meter/transaction.rs"]
mod meter;
mod rows;
#[path = "installed_sql.rs"]
mod sql;
pub mod store;

pub use errors::{driver_error_class, psycopg_class};
pub use meter::StoreMeter;
pub use store::{connect_options, InstallationStore, PgGuard, PgStore};
