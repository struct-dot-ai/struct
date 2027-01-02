//! The migration files, built into the binary, and how they are read and planned.
//!
//! A migration is a file `migrations/NNNN_name.sql`: SQL statements, each ending with `;`, in
//! which `{database}` stands for the configured database. Files are applied in the order of their
//! number, which starts at 1 and goes up, though not always by one: until the first release, work
//! in parallel takes numbers from ranges of its own. A file that has been applied anywhere is never
//! changed: the runner keeps each file's SHA-256 and refuses a database where it differs.

use std::fmt;

use sha2::{Digest, Sha256};

/// The placeholder for the configured database in a migration file.
pub const DATABASE: &str = "{database}";

/// Every migration file, in order. `tests` checks that this lists every file in `migrations/`.
const FILES: &[(&str, &str)] = &[
    (
        "0001_baseline.sql",
        include_str!("../migrations/0001_baseline.sql"),
    ),
    (
        "0040_observation_dead_letters.sql",
        include_str!("../migrations/0040_observation_dead_letters.sql"),
    ),
    (
        "0041_observation_batch_seed.sql",
        include_str!("../migrations/0041_observation_batch_seed.sql"),
    ),
    (
        "0042_observation_tail_fields.sql",
        include_str!("../migrations/0042_observation_tail_fields.sql"),
    ),
    (
        "0043_minute_timestamp_bounds.sql",
        include_str!("../migrations/0043_minute_timestamp_bounds.sql"),
    ),
    (
        "0045_log_count_join_order.sql",
        include_str!("../migrations/0045_log_count_join_order.sql"),
    ),
    (
        "0046_traces_ingested_at.sql",
        include_str!("../migrations/0046_traces_ingested_at.sql"),
    ),
];

/// One migration file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Migration {
    pub version: u32,
    /// The file name without its number and extension, such as `baseline`.
    pub name: &'static str,
    pub sql: &'static str,
}

impl Migration {
    /// The file's SHA-256, in hex.
    pub fn checksum(&self) -> String {
        hex(&Sha256::digest(self.sql.as_bytes()))
    }

    /// The statements to send, with `{database}` replaced.
    pub fn statements(&self, database: &str) -> Vec<String> {
        split(self.sql)
            .into_iter()
            .map(|statement| statement.replace(DATABASE, database))
            .collect()
    }
}

impl fmt::Display for Migration {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:04}_{}", self.version, self.name)
    }
}

/// Every migration, in order.
pub fn all() -> Vec<Migration> {
    FILES
        .iter()
        .map(|(file, sql)| {
            let (version, name) =
                parse_file_name(file).unwrap_or_else(|| panic!("{file} isn't named NNNN_name.sql"));
            Migration { version, name, sql }
        })
        .collect()
}

/// `0001_baseline.sql` is version 1, named `baseline`.
pub(crate) fn parse_file_name(file: &'static str) -> Option<(u32, &'static str)> {
    let stem = file.strip_suffix(".sql")?;
    let (number, name) = stem.split_once('_')?;
    if number.len() != 4 || !number.chars().all(|c| c.is_ascii_digit()) || name.is_empty() {
        return None;
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
    {
        return None;
    }
    Some((number.parse().ok()?, name))
}

/// The statements of a SQL text: split on `;` outside string literals, quoted names and comments.
/// A statement that holds only comments is dropped.
pub fn split(sql: &str) -> Vec<String> {
    let bytes = sql.as_bytes();
    let mut statements = Vec::new();
    let mut start = 0;
    let mut meaningful = false;
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\'' | b'"' | b'`' => {
                i = skip_quoted(bytes, i);
                meaningful = true;
                continue;
            }
            b'-' if bytes.get(i + 1) == Some(&b'-') => {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                i += 2;
                while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                    i += 1;
                }
                i = (i + 2).min(bytes.len());
                continue;
            }
            b';' => {
                if meaningful {
                    statements.push(sql[start..i].trim().to_string());
                }
                start = i + 1;
                meaningful = false;
            }
            c if !c.is_ascii_whitespace() => meaningful = true,
            _ => {}
        }
        i += 1;
    }
    if meaningful {
        statements.push(sql[start..].trim().to_string());
    }
    statements
}

/// The index just past the quoted literal or name that starts at `start`. A backslash escapes the
/// next character, and a doubled quote stands for one.
pub(crate) fn skip_quoted(bytes: &[u8], start: usize) -> usize {
    let quote = bytes[start];
    let mut i = start + 1;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            i += 2;
            continue;
        }
        if bytes[i] == quote {
            if bytes.get(i + 1) == Some(&quote) {
                i += 2;
                continue;
            }
            return i + 1;
        }
        i += 1;
    }
    bytes.len()
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// A migration the database records as applied.
#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize)]
pub struct Applied {
    pub version: u32,
    pub name: String,
    pub checksum: String,
}

/// Why the database can't be brought to this binary's head.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PlanError {
    /// An applied file differs from the one in this binary.
    Changed {
        version: u32,
        recorded: String,
        built_in: String,
    },
    /// The database records a migration this binary doesn't have: a newer binary applied it.
    Ahead { version: u32, name: String },
    /// A migration isn't applied though a later one is.
    OutOfOrder { missing: u32, later: u32 },
}

impl fmt::Display for PlanError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PlanError::Changed {
                version,
                recorded,
                built_in,
            } => write!(
                f,
                "migration {version:04} was applied from a file with SHA-256 {recorded}, but this \
                 binary's file has {built_in}: an applied migration must never change"
            ),
            PlanError::Ahead { version, name } => write!(
                f,
                "the database has migration {version:04}_{name}, which this binary doesn't know: \
                 a newer version of Struct applied it"
            ),
            PlanError::OutOfOrder { missing, later } => write!(
                f,
                "migration {missing:04} isn't applied, but {later:04} is: migrations apply in order"
            ),
        }
    }
}

impl std::error::Error for PlanError {}

/// The migrations still to apply, in order, given what the database records.
pub fn plan(built_in: &[Migration], applied: &[Applied]) -> Result<Vec<Migration>, PlanError> {
    for record in applied {
        match built_in.iter().find(|m| m.version == record.version) {
            None => {
                return Err(PlanError::Ahead {
                    version: record.version,
                    name: record.name.clone(),
                })
            }
            Some(migration) => {
                let checksum = migration.checksum();
                if checksum != record.checksum {
                    return Err(PlanError::Changed {
                        version: record.version,
                        recorded: record.checksum.clone(),
                        built_in: checksum,
                    });
                }
            }
        }
    }
    let highest = applied.iter().map(|record| record.version).max();
    let pending: Vec<Migration> = built_in
        .iter()
        .filter(|m| !applied.iter().any(|record| record.version == m.version))
        .copied()
        .collect();
    if let (Some(first), Some(highest)) = (pending.first(), highest) {
        if first.version < highest {
            return Err(PlanError::OutOfOrder {
                missing: first.version,
                later: highest,
            });
        }
    }
    Ok(pending)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(migration: &Migration) -> Applied {
        Applied {
            version: migration.version,
            name: migration.name.to_string(),
            checksum: migration.checksum(),
        }
    }

    fn two() -> Vec<Migration> {
        vec![
            Migration {
                version: 1,
                name: "one",
                sql: "SELECT 1;",
            },
            Migration {
                version: 2,
                name: "two",
                sql: "SELECT 2;",
            },
        ]
    }

    #[test]
    fn every_file_in_the_directory_is_built_in_in_order() {
        let directory = concat!(env!("CARGO_MANIFEST_DIR"), "/migrations");
        let mut on_disk: Vec<String> = std::fs::read_dir(directory)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .filter(|name| name.ends_with(".sql"))
            .collect();
        on_disk.sort();
        let built_in: Vec<&str> = FILES.iter().map(|(file, _)| *file).collect();
        assert_eq!(
            on_disk, built_in,
            "list every migration file in FILES, in order"
        );
        // Numbers go up, each work in its own range of them, so parallel changes never take the
        // same number; they need not be consecutive.
        let versions: Vec<u32> = all().iter().map(|migration| migration.version).collect();
        assert_eq!(versions.first(), Some(&1), "the baseline is 0001");
        assert!(
            versions.windows(2).all(|pair| pair[0] < pair[1]),
            "numbers go up: {versions:?}"
        );
    }

    #[test]
    fn file_names_are_parsed_or_refused() {
        assert_eq!(parse_file_name("0001_baseline.sql"), Some((1, "baseline")));
        assert_eq!(parse_file_name("0012_add_x_2.sql"), Some((12, "add_x_2")));
        for bad in [
            "1_baseline.sql",
            "0001-baseline.sql",
            "0001_.sql",
            "0001_Base.sql",
            "0001_a.txt",
        ] {
            assert_eq!(parse_file_name(bad), None, "{bad}");
        }
    }

    #[test]
    fn statements_split_outside_literals_names_and_comments() {
        let sql =
            "-- a comment; still a comment\nCREATE TABLE a (x String DEFAULT ';') ENGINE = Log;\n\
                   /* block; comment */ SELECT 'it''s; one', `odd;name`, \"x;y\" FROM a;\n\
                   SELECT 'esc\\';aped';\n-- trailing comment only\n";
        assert_eq!(
            split(sql),
            vec![
                "-- a comment; still a comment\nCREATE TABLE a (x String DEFAULT ';') ENGINE = Log",
                "/* block; comment */ SELECT 'it''s; one', `odd;name`, \"x;y\" FROM a",
                "SELECT 'esc\\';aped'",
            ]
        );
        assert_eq!(split("SELECT 1"), vec!["SELECT 1"]);
        assert!(split("-- nothing\n;\n  ;").is_empty());
    }

    #[test]
    fn the_database_is_put_in_place_of_its_placeholder() {
        let migration = Migration {
            version: 1,
            name: "x",
            sql: "CREATE TABLE IF NOT EXISTS {database}.t (a UInt8) ENGINE = Memory;\n\
                  SELECT * FROM system.tables WHERE database = '{database}';",
        };
        assert_eq!(
            migration.statements("telemetry"),
            vec![
                "CREATE TABLE IF NOT EXISTS telemetry.t (a UInt8) ENGINE = Memory",
                "SELECT * FROM system.tables WHERE database = 'telemetry'",
            ]
        );
    }

    #[test]
    fn an_empty_database_applies_everything() {
        assert_eq!(plan(&two(), &[]).unwrap(), two());
    }

    #[test]
    fn a_database_at_the_head_applies_nothing() {
        let all = two();
        let applied: Vec<Applied> = all.iter().map(record).collect();
        assert!(plan(&all, &applied).unwrap().is_empty());
    }

    #[test]
    fn an_older_database_applies_what_follows() {
        let all = two();
        assert_eq!(plan(&all, &[record(&all[0])]).unwrap(), vec![all[1]]);
    }

    #[test]
    fn a_changed_file_is_refused() {
        let all = two();
        let mut changed = record(&all[0]);
        changed.checksum = "0".repeat(64);
        assert!(matches!(
            plan(&all, &[changed]),
            Err(PlanError::Changed { version: 1, .. })
        ));
    }

    #[test]
    fn a_database_ahead_of_the_binary_is_refused() {
        let all = two();
        let mut applied: Vec<Applied> = all.iter().map(record).collect();
        applied.push(Applied {
            version: 3,
            name: "three".into(),
            checksum: "x".into(),
        });
        assert_eq!(
            plan(&all, &applied),
            Err(PlanError::Ahead {
                version: 3,
                name: "three".into()
            })
        );
    }

    #[test]
    fn a_gap_is_refused() {
        let all = two();
        assert_eq!(
            plan(&all, &[record(&all[1])]),
            Err(PlanError::OutOfOrder {
                missing: 1,
                later: 2
            })
        );
    }

    #[test]
    fn a_checksum_is_the_files_sha256() {
        let migration = Migration {
            version: 1,
            name: "x",
            sql: "abc",
        };
        assert_eq!(
            migration.checksum(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
