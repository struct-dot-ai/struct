//! Merges of `observation_events` build no automatic statistics.
//!
//! From ClickHouse 26.x a MergeTree table builds `minmax` and `uniq` statistics for every column
//! while it merges parts (`auto_statistics_types`). On `observation_events`, the table with the
//! most rows, they are a large share of the CPU its merges use. After applying the migrations and
//! releasing the migration lock, the runner switches them off there. That lowers merge CPU, and it can change the plans and latency
//! of reads of the table, Struct QL's included: the planner uses the statistics to order filters
//! and skip parts. Parts already written keep theirs, and reads still use them, until a merge
//! rewrites those parts. The runner leaves a server that doesn't know the setting (ClickHouse 25.8
//! builds no such statistics), and a table whose settings already name it, so an operator's own
//! choice stays. The change needs no lock: sending it twice, or from two runners at once, gives the
//! same table. It is best-effort. Where it fails (ClickHouse refuses it, for a login without the
//! grant or an engine that won't take it, gives no answer within [`WAIT`], the reply is lost, or a
//! gateway answers instead), the statistics may still be on, the runner warns and the start
//! carries on; every start checks again, so a change whose reply was lost needs no recovery.
//!
//! It learns whether the server knows the setting from `system.merge_tree_settings`. A login that
//! may not read that table still works: the runner then tries the setting, and takes ClickHouse's
//! refusal of an unknown setting as the answer.

use std::time::Duration;

use serde::Deserialize;

use crate::client::{quote, ClickHouse, Error};

/// The tables whose merges build no automatic statistics.
pub const TABLES: [&str; 1] = ["observation_events"];

const SETTING: &str = "auto_statistics_types";

/// The engines the setting is changed on, the ones it was tested on. On any other, such as
/// ClickHouse Cloud's `SharedMergeTree`, the operator sets it.
const ENGINES: [&str; 2] = ["MergeTree", "ReplicatedMergeTree"];

/// How long the runner waits for each statement of this step before it gives up on it.
pub const WAIT: Duration = Duration::from_secs(10);

/// ClickHouse's code for a login that may not read a table.
const ACCESS_DENIED: u32 = 497;
/// ClickHouse's code for a setting the server doesn't know.
const UNKNOWN_SETTING: u32 = 115;

#[derive(Debug, Deserialize)]
struct Table {
    name: String,
    engine: String,
    engine_full: String,
}

#[derive(Debug, Deserialize)]
struct Known {
    n: u64,
}

/// Whether the setting is changed on tables of `engine`.
fn tested(engine: &str) -> bool {
    ENGINES.contains(&engine)
}

/// Whether a table's settings leave automatic statistics to the server's default.
fn unset(engine_full: &str) -> bool {
    !setting_names(engine_full).contains(&SETTING)
}

/// The names the `SETTINGS` clause of a table's `engine_full` assigns. Quoted text (an engine
/// argument such as a Keeper path, or a setting's value) and parenthesised text are skipped, so a
/// ` SETTINGS ` or a comma inside them is not taken for the clause or a separator.
fn setting_names(engine_full: &str) -> Vec<&str> {
    // Byte offsets, outside quotes and parentheses, of each ` SETTINGS ` and each comma.
    let (mut clause, mut commas) = (None, Vec::new());
    let (mut quoted, mut escaped, mut depth) = (false, false, 0usize);
    for (at, c) in engine_full.char_indices() {
        if quoted {
            match c {
                _ if escaped => escaped = false,
                '\\' => escaped = true,
                '\'' => quoted = false,
                _ => {}
            }
            continue;
        }
        match c {
            '\'' => quoted = true,
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            ',' if depth == 0 && clause.is_some() => commas.push(at),
            ' ' if depth == 0
                && clause.is_none()
                && engine_full[at..].starts_with(" SETTINGS ") =>
            {
                clause = Some(at + " SETTINGS ".len());
            }
            _ => {}
        }
    }
    let Some(start) = clause else {
        return Vec::new();
    };
    let mut names = Vec::new();
    let mut from = start;
    for end in commas.into_iter().chain([engine_full.len()]) {
        if let Some((name, _)) = engine_full[from..end].split_once('=') {
            names.push(name.trim());
        }
        from = end + 1;
    }
    names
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
        .filter(|table| unset(&table.engine_full))
        .filter(|table| {
            let tested = tested(&table.engine);
            if !tested {
                tracing::info!(
                    table = table.name,
                    engine = table.engine,
                    "automatic statistics are left to the operator on this engine: set \
                     auto_statistics_types on the table to choose"
                );
            }
            tested
        })
        .map(|table| table.name)
        .collect())
}

/// Whether ClickHouse refused the statement because it doesn't know the setting: a server without
/// automatic statistics.
pub fn unsupported(error: &Error) -> bool {
    error.code() == Some(UNKNOWN_SETTING)
}

/// The statement that switches automatic statistics off on `table`.
pub fn statement(database: &str, table: &str) -> String {
    format!("ALTER TABLE {database}.{table} MODIFY SETTING {SETTING} = ''")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_tested_engines_get_the_setting() {
        assert!(tested("MergeTree"));
        assert!(tested("ReplicatedMergeTree"));
        for engine in [
            "SharedMergeTree",
            "ReplacingMergeTree",
            "SharedReplacingMergeTree",
            "Memory",
        ] {
            assert!(!tested(engine), "{engine}");
        }
    }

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
        // A Keeper path that holds ` SETTINGS ` and a comma, before the real clause.
        let keeper = "ReplicatedMergeTree('/clickhouse/t SETTINGS x = 1, y/{shard}', '{replica}') \
                      ORDER BY a SETTINGS index_granularity = 8192";
        assert!(unset(keeper));
        assert!(!unset(&format!(
            "{keeper}, auto_statistics_types = 'minmax'"
        )));
        assert!(unset(
            "ReplicatedMergeTree('/p/ SETTINGS auto_statistics_types = x', 'r') ORDER BY a"
        ));
        assert!(!unset(
            "MergeTree ORDER BY a SETTINGS storage_policy = 'it\\'s, auto_statistics_types = 1', \
             auto_statistics_types = ''"
        ));
        assert!(unset(
            "MergeTree ORDER BY a SETTINGS storage_policy = 'it\\'s, auto_statistics_types = 1'"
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
    fn the_statement_switches_them_off() {
        assert_eq!(
            statement("struct", "observation_events"),
            "ALTER TABLE struct.observation_events MODIFY SETTING auto_statistics_types = ''"
        );
    }
}
