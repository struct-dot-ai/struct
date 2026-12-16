//! The PostgreSQL schema that holds an installation's tables, named in configuration.

use std::fmt;

/// PostgreSQL truncates longer identifiers, so a longer name would silently name another schema.
const MAX_NAME_BYTES: usize = 63;

/// A schema name the store accepts: 1 to 63 lowercase ASCII letters, digits and underscores,
/// not starting with a digit or `pg_` (PostgreSQL reserves those).
///
/// Lowercase only, so the name means the same quoted or not: `psql` and other tools find the
/// tables whether or not a person quotes it. A name can still be a reserved word, such as
/// `select`: put [`Schema::quoted`] into SQL, never the bare name.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Schema(String);

/// Why a configured name can't be the schema.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InvalidSchemaName {
    pub name: String,
    pub reason: &'static str,
}

impl fmt::Display for InvalidSchemaName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{:?} can't name the PostgreSQL schema: {}",
            self.name, self.reason
        )
    }
}

impl std::error::Error for InvalidSchemaName {}

impl Schema {
    pub fn new(name: &str) -> Result<Schema, InvalidSchemaName> {
        let refuse = |reason| {
            Err(InvalidSchemaName {
                name: name.to_string(),
                reason,
            })
        };
        if name.is_empty() {
            return refuse("it is empty");
        }
        if name.len() > MAX_NAME_BYTES {
            return refuse("it is longer than 63 bytes");
        }
        if !name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
        {
            return refuse("use only lowercase letters, digits and underscores");
        }
        if name.as_bytes()[0].is_ascii_digit() {
            return refuse("it starts with a digit");
        }
        if name.starts_with("pg_") {
            return refuse("names starting with pg_ are reserved by PostgreSQL");
        }
        Ok(Schema(name.to_string()))
    }

    /// The name as configured.
    pub fn name(&self) -> &str {
        &self.0
    }

    /// The name as an SQL identifier, quoted. The name can hold no `"`, so nothing needs escaping.
    pub fn quoted(&self) -> String {
        format!("\"{}\"", self.0)
    }
}

impl fmt::Display for Schema {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_plain_lowercase_names() {
        for name in [
            "struct",
            "public",
            "_private",
            "a",
            "obs_2026",
            &"s".repeat(63),
        ] {
            let schema = Schema::new(name).unwrap();
            assert_eq!(schema.name(), name);
            assert_eq!(schema.quoted(), format!("\"{name}\""));
        }
    }

    #[test]
    fn refuses_names_postgresql_would_change_or_reserves() {
        for (name, reason) in [
            ("", "it is empty"),
            (&"s".repeat(64), "it is longer than 63 bytes"),
            (
                "Struct",
                "use only lowercase letters, digits and underscores",
            ),
            (
                "my-schema",
                "use only lowercase letters, digits and underscores",
            ),
            ("a\"b", "use only lowercase letters, digits and underscores"),
            ("a b", "use only lowercase letters, digits and underscores"),
            ("a\0b", "use only lowercase letters, digits and underscores"),
            ("é", "use only lowercase letters, digits and underscores"),
            ("1st", "it starts with a digit"),
            (
                "pg_struct",
                "names starting with pg_ are reserved by PostgreSQL",
            ),
        ] {
            let error = Schema::new(name).unwrap_err();
            assert_eq!(error.reason, reason, "{name:?}");
            assert_eq!(error.name, name);
        }
    }
}
