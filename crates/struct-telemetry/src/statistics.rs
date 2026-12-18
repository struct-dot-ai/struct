//! Merges skip statistics nothing reads.
//!
//! From ClickHouse 26.x a MergeTree table builds `minmax` and `uniq` statistics for every column
//! while it merges parts (`auto_statistics_types`). No Struct query reads them on
//! `observation_events`, the table with the most rows, and they are a large share of the CPU its
//! merges use. After applying the migrations, the runner switches them off there. It leaves a
//! server that doesn't know the setting (ClickHouse 25.8 builds no such statistics), and a table
//! whose settings already name it, so an operator's own choice stays.

use serde::Deserialize;

use crate::client::{quote, ClickHouse, Error};

/// The tables whose merges build no automatic statistics.
pub const TABLES: [&str; 1] = ["observation_events"];

const SETTING: &str = "auto_statistics_types";

#[derive(Debug, Deserialize)]
struct Table {
    name: String,
    engine_full: String,
}

#[derive(Debug, Deserialize)]
struct Known {
    n: u64,
}

/// Whether a table's settings leave automatic statistics to the server's default.
fn unset(engine_full: &str) -> bool {
    engine_full
        .split(" SETTINGS ")
        .nth(1)
        .is_none_or(|settings| !settings.contains(SETTING))
}

/// The tables in `database` whose merges still build automatic statistics.
pub async fn missing(clickhouse: &ClickHouse, database: &str) -> Result<Vec<String>, Error> {
    let known: Vec<Known> = clickhouse
        .rows(
            &format!(
                "SELECT count() AS n FROM system.merge_tree_settings WHERE name = {}",
                quote(SETTING)
            ),
            &[],
        )
        .await?;
    if known.first().map_or(0, |known| known.n) == 0 {
        return Ok(Vec::new());
    }
    let names: Vec<String> = TABLES.iter().map(|name| quote(name)).collect();
    let tables: Vec<Table> = clickhouse
        .rows(
            &format!(
                "SELECT name, engine_full FROM system.tables \
                 WHERE database = {} AND name IN ({}) ORDER BY name",
                quote(database),
                names.join(", ")
            ),
            &[],
        )
        .await?;
    Ok(tables
        .into_iter()
        .filter(|table| unset(&table.engine_full))
        .map(|table| table.name)
        .collect())
}

/// The statement that switches automatic statistics off on `table`.
pub fn statement(database: &str, table: &str) -> String {
    format!("ALTER TABLE {database}.{table} MODIFY SETTING {SETTING} = ''")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_table_that_names_no_statistics_setting_gets_one() {
        assert!(unset(
            "MergeTree PARTITION BY toDate(Timestamp) ORDER BY (ServiceName) \
             SETTINGS index_granularity = 8192, ttl_only_drop_parts = 1"
        ));
        assert!(unset("MergeTree ORDER BY a"));
    }

    #[test]
    fn a_table_that_names_the_setting_is_left_alone() {
        assert!(!unset(
            "MergeTree ORDER BY a SETTINGS index_granularity = 8192, auto_statistics_types = ''"
        ));
        assert!(!unset(
            "MergeTree ORDER BY a SETTINGS auto_statistics_types = 'minmax'"
        ));
    }

    #[test]
    fn the_statement_switches_them_off() {
        assert_eq!(
            statement("struct", "observation_events"),
            "ALTER TABLE struct.observation_events MODIFY SETTING auto_statistics_types = ''"
        );
    }
}
