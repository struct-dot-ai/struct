//! Run the API alone with its key store and Observations in memory, to try it or check it by hand.
//! The in-memory stores are discarded when the example stops.
//!
//! ```sh
//! STRUCT_DATA_DIR=/tmp/struct-try cargo run -p struct-api --example serve
//! export STRUCT_MODE=self-hosted STRUCT_API_URL=http://127.0.0.1:8080
//! export STRUCT_TOKEN_MODE=self-hosted STRUCT_TOKEN_ORIGIN=http://127.0.0.1:8080
//! STRUCT_TOKEN=$(cat /tmp/struct-try/admin-key) struct keys ingest list
//! ```
//!
//! | Variable | Default | Meaning |
//! |---|---|---|
//! | `STRUCT_API_ADDR` | `127.0.0.1:8080` | Where to listen |
//! | `STRUCT_DATA_DIR` | `./struct-data` | Where the administrator key is written at first start |
//! | `STRUCT_ADMIN_KEY_FILE` | | A file holding the administrator key to use instead |
//! | `STRUCT_INSTALLATION_ID` | `local` | Written into every signed key and Observation runtime descriptor (`scope.scopeId`) |
//! | `STRUCT_API_KEY_ISSUANCE` | `legacy` | `legacy`, `signed` or `paused` |
//! | `STRUCT_LOG_FORMAT` | `json` | `json` or `text` |

use std::path::PathBuf;
use std::sync::Arc;

use struct_api::auth::bootstrap::{ensure_admin_key, ensure_signing_secret, AdminKeySource};
use struct_api::logging::{self, Format};
use struct_api::store::MemoryStore;
use struct_api::time::SystemClock;
use struct_api::{router, serve, ApiConfig, App, AppParts, InstallationKeys, Limits};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let format = if std::env::var("STRUCT_LOG_FORMAT").as_deref() == Ok("text") {
        Format::Text
    } else {
        Format::Json
    };
    logging::init(format);
    let address = std::env::var("STRUCT_API_ADDR").unwrap_or_else(|_| "127.0.0.1:8080".into());
    let installation_id =
        std::env::var("STRUCT_INSTALLATION_ID").unwrap_or_else(|_| "local".into());
    let api_key_issuance = match std::env::var("STRUCT_API_KEY_ISSUANCE") {
        Ok(value) => value.parse()?,
        Err(std::env::VarError::NotPresent) => Default::default(),
        Err(error) => return Err(error.into()),
    };
    let store = Arc::new(MemoryStore::new());
    let clock = Arc::new(SystemClock);
    let admin = match std::env::var("STRUCT_ADMIN_KEY_FILE") {
        Ok(file) => AdminKeySource::Given(std::fs::read_to_string(file)?),
        Err(_) => {
            let dir = PathBuf::from(
                std::env::var("STRUCT_DATA_DIR").unwrap_or_else(|_| "struct-data".into()),
            );
            std::fs::create_dir_all(&dir)?;
            AdminKeySource::WriteTo(dir.join("admin-key"))
        }
    };
    let outcome = ensure_admin_key(store.as_ref(), clock.as_ref(), admin).await?;
    tracing::info!(?outcome, "administrator key ready");
    let signing_secret = ensure_signing_secret(store.as_ref(), None).await?;
    let app = App::new(AppParts {
        store,
        clock,
        signing_secret,
        verify_only: Vec::new(),
        config: ApiConfig {
            installation_id,
            api_key_issuance,
        },
    })
    .with_observations_in_memory();
    let listener = tokio::net::TcpListener::bind(&address).await?;
    tracing::info!(address = %listener.local_addr()?, "serving the Struct API");
    serve(
        listener,
        router(InstallationKeys::new(app), Limits::default()),
        async {
            let _ = tokio::signal::ctrl_c().await;
        },
    )
    .await?;
    Ok(())
}
