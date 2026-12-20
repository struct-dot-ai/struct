//! Bring a ClickHouse database to the head of the migrations, and print what was done.
//!
//! ```sh
//! CLICKHOUSE_URL=http://localhost:8123 CLICKHOUSE_USER=default CLICKHOUSE_PASSWORD=... \
//! CLICKHOUSE_DATABASE=struct cargo run -p struct-telemetry --example migrate [status]
//! ```

use std::process::ExitCode;

use struct_telemetry::{Config, Runner};

fn var(name: &str, default: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| default.to_string())
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let config = Config::new(
        &var("CLICKHOUSE_URL", "http://localhost:8123"),
        &var("CLICKHOUSE_USER", "default"),
        &var("CLICKHOUSE_PASSWORD", ""),
        &var("CLICKHOUSE_DATABASE", "default"),
    );
    let runner = match Runner::new(config) {
        Ok(runner) => runner,
        Err(error) => {
            eprintln!("{error}");
            return ExitCode::FAILURE;
        }
    };
    if std::env::args().nth(1).as_deref() == Some("status") {
        return match runner.status().await {
            Ok(status) => {
                println!("{status:#?}");
                ExitCode::SUCCESS
            }
            Err(error) => {
                eprintln!("{error}");
                ExitCode::FAILURE
            }
        };
    }
    let started = std::time::Instant::now();
    match runner.migrate().await {
        Ok(report) => {
            println!(
                "applied {:?}; deduplication window set on {:?}; automatic statistics off on {:?}, \
                 failed or unconfirmed adjustments on {:?}; {} ms",
                report.applied,
                report.deduplication_set,
                report.statistics_off,
                report.statistics_kept,
                started.elapsed().as_millis()
            );
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("{error}");
            ExitCode::FAILURE
        }
    }
}
