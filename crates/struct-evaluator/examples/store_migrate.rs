//! Apply the installation's PostgreSQL tables (`struct-store`'s migrations) to `STRUCT_POSTGRES_SCHEMA`
//! in `STRUCT_POSTGRES_URL`, as the server's schema step does before its roles start.
//!
//! ```text
//! STRUCT_POSTGRES_URL=postgresql://struct@localhost/struct cargo run --example store_migrate
//! ```

use std::process::ExitCode;

#[tokio::main]
async fn main() -> ExitCode {
    let url = std::env::var("STRUCT_POSTGRES_URL").unwrap_or_default();
    let schema = std::env::var("STRUCT_POSTGRES_SCHEMA").unwrap_or_else(|_| "struct".into());
    let result = async {
        let schema = struct_store::Schema::new(&schema).map_err(|e| e.to_string())?;
        let options = struct_store::connect_options(&url).map_err(|e| e.to_string())?;
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(2)
            .connect_with(options)
            .await
            .map_err(|e| e.to_string())?;
        let report =
            struct_store::migrate(&pool, &schema, &struct_store::MigrateOptions::default())
                .await
                .map_err(|e| e.to_string())?;
        Ok::<_, String>(report)
    }
    .await;
    match result {
        Ok(report) => {
            println!("migrate: applied {:?}", report.applied);
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("migrate: {error}");
            ExitCode::FAILURE
        }
    }
}
