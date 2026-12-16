//! The evaluator, configured from the environment (`struct_evaluator::settings`), as the server's
//! `evaluator` role runs it: it checks monitors and sends their alerts until SIGTERM or SIGINT, then
//! lets running checks and sends finish. Unlike the role, it reports no readiness: the role's
//! `/readyz` does.
//!
//! ```text
//! STRUCT_POSTGRES_URL=postgresql://struct@localhost/struct cargo run --example evaluator
//! ```
//!
//! `RUST_LOG` sets what it logs (`info` by default).

use std::process::ExitCode;

#[tokio::main]
async fn main() -> ExitCode {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_ansi(false)
        .init();
    match struct_evaluator::Settings::from_env() {
        Ok(settings) => ExitCode::from(struct_evaluator::run(settings).await),
        Err(error) => {
            eprintln!("evaluator: {error}");
            ExitCode::from(2)
        }
    }
}
