//! Merges of `observation_events` build no automatic statistics.
//!
//! From ClickHouse 26.x a MergeTree table builds `minmax` and `uniq` statistics for every column
//! while it merges parts (`auto_statistics_types`). On `observation_events`, the table with the
//! most rows, they are a large share of the CPU its merges use. After applying the migrations, the
//! runner switches them off there. That lowers merge CPU, and it can change the plans and latency
//! of reads of the table, Struct QL's included: the planner uses the statistics to order filters
//! and skip parts. Parts already written keep theirs, and reads still use them, until a merge
//! rewrites those parts. The runner leaves a server that doesn't know the setting (ClickHouse 25.8
//! builds no such statistics), and a table whose settings already name it, so an operator's own
//! choice stays. Where ClickHouse refuses the change, for a login without the grant or an engine
//! that won't take it, the statistics stay on, the runner warns and the start carries on.
//!
//! It learns whether the server knows the setting from `system.merge_tree_settings`. A login that
//! may not read that table still works: the runner then tries the setting, and takes ClickHouse's
//! refusal of an unknown setting as the answer.

use serde::Deserialize;

use crate::client::{quote, ClickHouse, Error};

/// The tables whose merges build no automatic statistics.
pub const TABLES: [&str; 1] = ["observation_events"];

const SETTING: &str = "auto_statistics_types";

/// ClickHouse's code for a login that may not read a table.
const ACCESS_DENIED: u32 = 497;
/// ClickHouse's code for a setting the server doesn't know.
const UNKNOWN_SETTING: u32 = 115;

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
        .is_none_or(|settings| {
            !settings.split(',').any(|setting| {
                setting
                    .split_once('=')
                    .is_some_and(|(name, _)| name.trim() == SETTING)
            })
        })
}

/// The tables in `database` whose merges still build automatic statistics.
pub async fn missing(clickhouse: &ClickHouse, database: &str) -> Result<Vec<String>, Error> {
    let known: Result<Vec<Known>, Error> = clickhouse
        .rows(
            &format!(
                "SELECT count() AS n FROM system.merge_tree_settings WHERE name = {}",
                quote(SETTING)
            ),
            &[],
        )
        .await;
    match known {
        Ok(known) if known.first().map_or(0, |known| known.n) == 0 => return Ok(Vec::new()),
        Ok(_) => {}
        // Not allowed to look: try the setting, and let ClickHouse answer.
        Err(error) if error.code() == Some(ACCESS_DENIED) => {}
        Err(error) => return Err(error),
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

/// Whether ClickHouse refused the statement because it doesn't know the setting: a server without
/// automatic statistics.
pub fn unsupported(error: &Error) -> bool {
    error.code() == Some(UNKNOWN_SETTING)
}

/// Whether ClickHouse answered the change with an error code of its own, such as a login that may
/// not change table settings or an engine that won't take it. Statistics off is a performance
/// setting, so such a refusal leaves them on and never stops a start. A connection that failed
/// before an answer, or a gateway's answer without a ClickHouse error code, is not a refusal:
/// ClickHouse may have applied the change.
pub fn refused(error: &Error) -> bool {
    matches!(error, Error::Server { code: Some(_), .. })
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
        assert!(unset(
            "MergeTree ORDER BY a SETTINGS storage_policy = 'auto_statistics_types', \
             index_granularity = 8192"
        ));
    }

    #[test]
    fn a_table_that_names_the_setting_is_left_alone() {
        assert!(!unset(
            "MergeTree ORDER BY a SETTINGS index_granularity = 8192, auto_statistics_types = ''"
        ));
        assert!(!unset(
            "MergeTree ORDER BY a SETTINGS auto_statistics_types = 'minmax'"
        ));
        assert!(!unset(
            "MergeTree ORDER BY a SETTINGS auto_statistics_types = 'minmax, uniq', \
             index_granularity = 8192"
        ));
    }

    #[test]
    fn only_an_unknown_setting_means_unsupported() {
        let refused = |code| Error::Server {
            code: Some(code),
            name: None,
            status: 500,
            message: String::new(),
        };
        assert!(unsupported(&refused(UNKNOWN_SETTING)));
        assert!(!unsupported(&refused(ACCESS_DENIED)));
        assert!(!unsupported(&Error::Transport("timed out".into())));
    }

    #[test]
    fn an_error_code_from_clickhouse_is_a_refusal_and_a_gateway_or_lost_connection_is_not() {
        let answered = |code, status| Error::Server {
            code,
            name: None,
            status,
            message: String::new(),
        };
        assert!(refused(&answered(Some(ACCESS_DENIED), 500)));
        assert!(refused(&answered(Some(48), 500)));
        for status in [502, 503, 504] {
            let gateway = answered(None, status);
            assert!(!refused(&gateway) && gateway.unanswered(), "{status}");
        }
        let lost = Error::Transport("connection closed".into());
        assert!(!refused(&lost) && lost.unanswered());
    }

    #[test]
    fn the_statement_switches_them_off() {
        assert_eq!(
            statement("struct", "observation_events"),
            "ALTER TABLE struct.observation_events MODIFY SETTING auto_statistics_types = ''"
        );
    }
}
