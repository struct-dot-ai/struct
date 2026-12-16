//! A retried insert is stored once, on one ClickHouse server as on a replicated one.
//!
//! The collector and the Observation writer send an insert again when they get no answer, though
//! ClickHouse may have stored it already. A replicated or shared table (ClickHouse Cloud) drops an
//! insert whose data it stored recently, by default. A plain `MergeTree` table on one server does
//! so only when its `non_replicated_deduplication_window` is set: 0, its default, stores the retry
//! as a second copy. After applying the migrations, the runner sets that window on the tables
//! writers insert into, and only where the engine is a plain one; Cloud's tables are left as they
//! are.
//!
//! Measured on ClickHouse 26.6.8.7: with the window set, an insert sent again is dropped, sync or
//! asynchronous, alone or flushed together with new rows, and on a table with a column filled by
//! `DEFAULT now64(9)` that the insert doesn't name. ClickHouse 25.8 stores the retry again on such
//! a table, and deduplicates asynchronous inserts only in part.

use serde::Deserialize;

use crate::client::{quote, ClickHouse, Error};

/// How many recent inserts each table remembers. The collector retries a batch for up to five
/// minutes; this covers about 30 inserts a second into one table over that time.
pub const WINDOW: u64 = 10_000;

/// The tables writers insert into.
pub const TABLES: [&str; 13] = [
    "otel_traces",
    "otel_logs",
    "otel_metrics_gauge",
    "otel_metrics_sum",
    "otel_metrics_histogram",
    "otel_metrics_exponential_histogram",
    "otel_metrics_summary",
    "observation_events",
    "observation_spans",
    "observation_encodings",
    "observation_bindings",
    "observation_resources",
    "observation_dead_letters",
];

const SETTING: &str = "non_replicated_deduplication_window";

#[derive(Debug, Deserialize)]
struct Table {
    name: String,
    engine: String,
    engine_full: String,
}

/// Whether a table needs the window: a plain MergeTree-family engine whose window is below
/// [`WINDOW`].
fn needs_window(engine: &str, engine_full: &str) -> bool {
    if !engine.ends_with("MergeTree")
        || engine.starts_with("Replicated")
        || engine.starts_with("Shared")
    {
        return false;
    }
    window_of(engine_full).unwrap_or(0) < WINDOW
}

/// The window a table's settings name, if they name one.
fn window_of(engine_full: &str) -> Option<u64> {
    let settings = engine_full.split(" SETTINGS ").nth(1)?;
    settings.split(',').find_map(|setting| {
        let (name, value) = setting.split_once('=')?;
        (name.trim() == SETTING)
            .then(|| value.trim().parse().ok())
            .flatten()
    })
}

/// The tables in `database` that still need the window.
pub async fn missing(clickhouse: &ClickHouse, database: &str) -> Result<Vec<String>, Error> {
    let names: Vec<String> = TABLES.iter().map(|name| quote(name)).collect();
    let tables: Vec<Table> = clickhouse
        .rows(
            &format!(
                "SELECT name, engine, engine_full FROM system.tables \
                 WHERE database = {} AND name IN ({}) ORDER BY name",
                quote(database),
                names.join(", ")
            ),
            &[],
        )
        .await?;
    Ok(tables
        .into_iter()
        .filter(|table| needs_window(&table.engine, &table.engine_full))
        .map(|table| table.name)
        .collect())
}

/// The statement that sets the window on `table`.
pub fn statement(database: &str, table: &str) -> String {
    format!("ALTER TABLE {database}.{table} MODIFY SETTING {SETTING} = {WINDOW}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_plain_table_without_the_window_needs_it() {
        let full = "MergeTree PARTITION BY toDate(Timestamp) ORDER BY (ServiceName) TTL x \
                    SETTINGS index_granularity = 8192, ttl_only_drop_parts = 1";
        assert!(needs_window("MergeTree", full));
        assert!(needs_window(
            "ReplacingMergeTree",
            "ReplacingMergeTree(LastSeen) ORDER BY a"
        ));
    }

    #[test]
    fn a_plain_table_with_the_window_is_left_alone() {
        let full = "MergeTree ORDER BY a SETTINGS index_granularity = 8192, \
                    non_replicated_deduplication_window = 10000";
        assert!(!needs_window("MergeTree", full));
        let smaller = "MergeTree ORDER BY a SETTINGS non_replicated_deduplication_window = 100";
        assert!(needs_window("MergeTree", smaller));
    }

    #[test]
    fn replicated_and_shared_tables_are_left_alone() {
        assert!(!needs_window(
            "ReplicatedMergeTree",
            "ReplicatedMergeTree('/t', 'r') ORDER BY a"
        ));
        assert!(!needs_window(
            "SharedMergeTree",
            "SharedMergeTree ORDER BY a"
        ));
        assert!(!needs_window(
            "SharedReplacingMergeTree",
            "SharedReplacingMergeTree ORDER BY a"
        ));
        assert!(!needs_window("Memory", "Memory"));
    }
}
