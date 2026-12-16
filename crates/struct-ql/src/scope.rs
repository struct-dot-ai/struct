//! Where a run's reads go, and how they are kept to one share of the tables when several shares live
//! in them: the caller's choice, passed to each run ([`crate::Evaluation::new`],
//! [`crate::results::QueryRun::new`]) and to the catalog and status reads
//! ([`crate::rollups::catalog_reads_in`], [`crate::monitor_conditions::ingested_at_status_sql`]).
//!
//! Two forms:
//!
//! - **Shared tables** ([`ReadScope::with_share`]): every read carries a read setting that names its
//!   share, the tables' views keep to the rows of that share, and typed Observation records, which
//!   don't store it, carry it as an attribute read back from the setting. Some attribute keys are
//!   never shown in results.
//! - **One installation** ([`ReadScope::single`]): the tables hold one installation's data. Reads
//!   carry no such setting, no SQL reads one, typed records carry no extra attribute, and no key is
//!   held back: a name the shared form gives a meaning to (its share attribute) is an ordinary
//!   attribute here, read as stored like any other.
//!
//! The catalog and status reads name their tables with the scope's database. No run has a default
//! scope: the names of a share (its setting, its attribute, the keys held back and the words) are
//! its caller's.

use crate::value::SettingValue;

/// The share of the tables a run reads, where several are kept apart in them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Share {
    /// The read setting that names the share. Every read carries it, and a statement that needs
    /// the share's name reads it back (`getSetting`).
    pub setting: String,
    /// The setting's value for this run.
    pub value: String,
    /// The attribute rows of the share are stamped with. Typed Observation records don't store it,
    /// so a read fills it from the setting.
    pub attribute: String,
}

/// What texts call the one whose data a run reads, in the caller's words.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Words {
    /// The one that holds the data: "the {owner} has no samples of it".
    pub owner: String,
    /// Where its data and deployments are: "in this {place}", "the {place}'s deployments".
    pub place: String,
}

impl Words {
    /// One installation's: "installation" for both.
    pub fn installation() -> Words {
        Words {
            owner: "installation".to_string(),
            place: "installation".to_string(),
        }
    }
}

/// Where a run's reads go and what they are kept to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReadScope {
    /// The database the reads that name one name: the rollup catalog and the logs' status view.
    /// The telemetry views are named without one, so they are read in the connection's database.
    pub database: String,
    /// The share the run reads; None: the tables hold one installation's data.
    pub share: Option<Share>,
    /// Attribute keys results never show: a key that starts with any of these.
    pub hidden: Vec<String>,
    /// What error texts and notes call the one whose data the run reads.
    pub words: Words,
}

/// What every typed Observation record carries besides its encoded fields: an attribute whose value
/// a read takes from a setting.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stamp {
    pub attribute: String,
    /// The SQL expression of its value.
    pub value_sql: String,
}

impl ReadScope {
    /// One installation's tables in `database`: no share, nothing held back.
    pub fn single(database: impl Into<String>) -> ReadScope {
        ReadScope {
            database: database.into(),
            share: None,
            hidden: Vec::new(),
            words: Words::installation(),
        }
    }

    /// Shared tables in `database`: the run's share is the read setting `setting` with `value`,
    /// typed records are stamped with `attribute`, `hidden` keys are held back, texts are in
    /// `words`.
    pub fn with_share(
        database: impl Into<String>,
        setting: impl Into<String>,
        value: impl Into<String>,
        attribute: impl Into<String>,
        hidden: Vec<String>,
        words: Words,
    ) -> ReadScope {
        ReadScope {
            database: database.into(),
            share: Some(Share {
                setting: setting.into(),
                value: value.into(),
                attribute: attribute.into(),
            }),
            hidden,
            words,
        }
    }

    /// The settings every read carries for the share: none for one installation.
    pub fn settings(&self) -> Vec<(String, SettingValue)> {
        self.share
            .iter()
            .map(|s| (s.setting.clone(), SettingValue::Str(s.value.clone())))
            .collect()
    }

    /// What typed records are stamped with: the share's attribute, read from its setting.
    pub fn stamp(&self) -> Option<Stamp> {
        self.share.as_ref().map(|s| Stamp {
            attribute: s.attribute.clone(),
            value_sql: format!("toString(getSetting({}))", sql_string(&s.setting)),
        })
    }

    /// Whether results hold back the unqualified attribute `key`: it starts with a hidden prefix.
    /// [`crate::compile::decode::hidden`] reads the `attributes.` and `resource.` spellings.
    pub fn hides(&self, key: &str) -> bool {
        self.hidden.iter().any(|h| key.starts_with(h.as_str()))
    }

    /// `table` in the scope's database, as a statement names it: the database bare when it is a
    /// plain identifier, else quoted (`` `my-db` ``, a backtick or backslash in it escaped).
    pub fn table(&self, table: &str) -> String {
        format!("{}.{table}", identifier(&self.database))
    }
}

/// A ClickHouse identifier: bare when it is letters, digits and `_` not starting with a digit,
/// else in backticks with a backtick or backslash escaped.
fn identifier(name: &str) -> String {
    let plain = name
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    if plain {
        return name.to_string();
    }
    let mut out = String::with_capacity(name.len() + 2);
    out.push('`');
    for c in name.chars() {
        if c == '`' || c == '\\' {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('`');
    out
}

/// A ClickHouse string literal: single quotes, a quote or backslash escaped.
pub(crate) fn sql_string(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 2);
    out.push('\'');
    for c in text.chars() {
        if c == '\'' || c == '\\' {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('\'');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_installation_reads_with_no_share() {
        let scope = ReadScope::single("telemetry");
        assert!(scope.settings().is_empty() && scope.stamp().is_none());
        assert!(!scope.hides("service.name") && !scope.hides("fixture.case"));
        assert_eq!(scope.table("rollup_overflow"), "telemetry.rollup_overflow");
        assert_eq!(
            ReadScope::single("struct-telemetry").table("rollup_overflow"),
            "`struct-telemetry`.rollup_overflow"
        );
        assert_eq!(ReadScope::single("a`b").table("t"), "`a\\`b`.t");
    }
}
