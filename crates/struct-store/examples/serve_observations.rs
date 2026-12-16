//! Run the API with Observations in PostgreSQL, to try the pipeline against a real database: the
//! migrations are applied at start, keys stay in memory, and each publication's configuration is
//! built in the background. Wiring these pieces into `struct-server`'s `api` role comes later.
//!
//! ```sh
//! STRUCT_DATABASE_URL=postgres://user:password@127.0.0.1:5432/struct STRUCT_DATA_DIR=/tmp/struct-try \
//!     cargo run -p struct-store --features api --example serve_observations
//! ```
//!
//! | Variable | Default | Meaning |
//! |---|---|---|
//! | `STRUCT_DATABASE_URL` | (required) | PostgreSQL, directly or through PgBouncer in transaction mode |
//! | `STRUCT_DATABASE_SCHEMA` | `struct` | The schema that holds the installation's tables |
//! | `STRUCT_API_ADDR` | `127.0.0.1:8080` | Where to listen |
//! | `STRUCT_DATA_DIR` | `./struct-data` | Where the administrator key is written at first start |

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use sqlx::postgres::PgPoolOptions;
use struct_api::auth::bootstrap::{ensure_admin_key, ensure_signing_secret, AdminKeySource};
use struct_api::logging::{self, Format};
use struct_api::observations::{Observations, ObservationsConfig};
use struct_api::store::MemoryStore;
use struct_api::time::SystemClock;
use struct_api::{router, serve, ApiConfig, App, AppParts, InstallationKeys, Limits};
use struct_store::{connect_options, migrate, MigrateOptions, PgObservations, Schema};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    logging::init(Format::Text);
    let url = std::env::var("STRUCT_DATABASE_URL").map_err(|_| "set STRUCT_DATABASE_URL")?;
    let schema =
        Schema::new(&std::env::var("STRUCT_DATABASE_SCHEMA").unwrap_or_else(|_| "struct".into()))?;
    let pool = PgPoolOptions::new()
        .max_connections(8)
        .connect_with(connect_options(&url)?)
        .await?;
    let report = migrate(&pool, &schema, &MigrateOptions::default()).await?;
    tracing::info!(applied = ?report.applied, "migrations applied");

    let keys = Arc::new(MemoryStore::new());
    let clock = Arc::new(SystemClock);
    let dir =
        PathBuf::from(std::env::var("STRUCT_DATA_DIR").unwrap_or_else(|_| "struct-data".into()));
    std::fs::create_dir_all(&dir)?;
    ensure_admin_key(
        keys.as_ref(),
        clock.as_ref(),
        AdminKeySource::WriteTo(dir.join("admin-key")),
    )
    .await?;
    let signing_secret = ensure_signing_secret(keys.as_ref(), None).await?;
    // Keys live in memory here, not in this schema's `keys` table.
    let store = Arc::new(PgObservations::new(pool, schema).with_keys_here(false));
    let observations = Observations::new(store, ObservationsConfig::default());
    let sweep = observations.builder().sweep(Duration::from_secs(5));
    let app = App::new(AppParts {
        store: keys,
        clock,
        signing_secret,
        verify_only: Vec::new(),
        config: ApiConfig::default(),
    })
    .with_observations(observations);
    let address = std::env::var("STRUCT_API_ADDR").unwrap_or_else(|_| "127.0.0.1:8080".into());
    let listener = tokio::net::TcpListener::bind(&address).await?;
    tracing::info!(address = %listener.local_addr()?, "serving the Struct API with Observations in PostgreSQL");
    serve(
        listener,
        router(InstallationKeys::new(app), Limits::default()),
        async {
            let _ = tokio::signal::ctrl_c().await;
        },
    )
    .await?;
    sweep.abort();
    Ok(())
}
