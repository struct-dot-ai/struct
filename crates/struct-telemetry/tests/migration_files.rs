//! What every migration file must hold, checked without ClickHouse.

use struct_telemetry::{dedup, migrations};

/// The statements of every migration, as written (with `{database}`).
fn statements() -> Vec<(String, String)> {
    migrations::all()
        .iter()
        .flat_map(|migration| {
            migrations::split(migration.sql)
                .into_iter()
                .map(move |statement| (migration.to_string(), statement))
        })
        .collect()
}

/// The statement without its leading comments, its words single-spaced.
fn words(statement: &str) -> String {
    let code: Vec<&str> = statement
        .lines()
        .filter(|line| !line.trim_start().starts_with("--"))
        .collect();
    code.join(" ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

#[test]
fn every_statement_can_run_again() {
    // A migration that stopped part-way runs again from its first statement.
    let idempotent = [
        "CREATE TABLE IF NOT EXISTS ",
        "CREATE VIEW IF NOT EXISTS ",
        "CREATE MATERIALIZED VIEW IF NOT EXISTS ",
        "CREATE OR REPLACE VIEW ",
        "DROP TABLE IF EXISTS ",
        "DROP VIEW IF EXISTS ",
        "ALTER TABLE ",
    ];
    for (migration, statement) in statements() {
        let words = words(&statement);
        assert!(
            idempotent.iter().any(|start| words.starts_with(start)),
            "{migration}: a statement that may not run twice: {}",
            &words[..words.len().min(120)]
        );
        if words.starts_with("ALTER TABLE ") {
            assert!(
                words.contains(" IF NOT EXISTS ")
                    || words.contains(" IF EXISTS ")
                    || words.contains(" MODIFY "),
                "{migration}: an ALTER that may not run twice: {}",
                &words[..words.len().min(120)]
            );
        }
    }
}

#[test]
fn every_object_is_in_the_configured_database() {
    for (migration, statement) in statements() {
        let words = words(&statement);
        let created = words
            .split_whitespace()
            .find(|word| word.contains('.') && !word.starts_with('\'') && !word.starts_with('('))
            .unwrap_or_default();
        assert!(
            created.starts_with(migrations::DATABASE),
            "{migration}: name objects as {}.<name>: {}",
            migrations::DATABASE,
            &words[..words.len().min(120)]
        );
        assert!(
            !words.contains("default."),
            "{migration}: names the default database"
        );
    }
}

#[test]
fn the_deduplicated_tables_are_tables_the_migrations_create() {
    let all: String = statements()
        .into_iter()
        .map(|(_, s)| words(&s))
        .collect::<Vec<_>>()
        .join("\n");
    for table in dedup::TABLES {
        assert!(
            all.contains(&format!(
                "CREATE TABLE IF NOT EXISTS {}.{table} ",
                migrations::DATABASE
            )),
            "{table} isn't created by a migration"
        );
    }
}

#[test]
fn the_baseline_creates_fifty_objects() {
    let baseline = &migrations::all()[0];
    assert_eq!(baseline.to_string(), "0001_baseline");
    assert_eq!(migrations::split(baseline.sql).len(), 50);
}
