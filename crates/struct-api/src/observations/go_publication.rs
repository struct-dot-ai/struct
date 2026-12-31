use ring::digest::{digest, SHA256};
use serde::Deserialize;
use serde_json::Value;

use super::encoding::hex;
use super::model::ScopeRow;

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub(super) enum ArgumentType {
    Bool,
    Int,
}

#[derive(Debug)]
pub(super) struct GoDefinition {
    pub entry: Option<GoEntry>,
    pub counting: bool,
}

#[derive(Debug)]
pub(super) struct GoEntry {
    pub package: String,
    pub function: String,
    pub captures: Vec<(String, ArgumentType)>,
}

#[derive(Clone, Debug, Deserialize)]
struct Entry {
    package: String,
    function: String,
    argument: String,
    argument_type: ArgumentType,
}

#[derive(Deserialize)]
struct Catalog {
    binary_sha256: String,
    preparation: Entry,
}

/// Publication enrollment for one scope lifetime and one pinned build catalog. It does not
/// authorize SDK reads.
#[derive(Clone, Debug)]
pub struct GoPreparedPublication {
    service: String,
    environment: String,
    incarnation: String,
    entry: Entry,
}

impl GoPreparedPublication {
    pub fn from_pinned_catalog(
        service: String,
        environment: String,
        incarnation: String,
        binary_sha256: &str,
        catalog_sha256: &str,
        catalog_json: &str,
    ) -> Result<Self, &'static str> {
        let fits = |value: &str, max| !value.is_empty() && value.chars().count() <= max;
        if !fits(&service, 255) || !fits(&environment, 255) || !fits(&incarnation, 64) {
            return Err(
                "Go publication needs an exact service, environment and scope incarnation.",
            );
        }
        if !fits(catalog_json, 8192)
            || hex(digest(&SHA256, catalog_json.as_bytes()).as_ref()) != catalog_sha256
        {
            return Err("Go publication catalog does not match its pinned hash.");
        }
        let invalid = "Go publication needs a valid prepared catalog.";
        let catalog: Value = serde_json::from_str(catalog_json).map_err(|_| invalid)?;
        if !catalog.is_object() || !catalog["preparation"].is_object() {
            return Err(invalid);
        }
        let catalog: Catalog = serde_json::from_value(catalog).map_err(|_| invalid)?;
        if binary_sha256.len() != 64
            || !binary_sha256
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            || catalog.binary_sha256 != binary_sha256
        {
            return Err("Go publication catalog does not match the pinned executable.");
        }
        let entry = catalog.preparation;
        if [&entry.package, &entry.function, &entry.argument]
            .into_iter()
            .any(|name| !fits(name, 255))
        {
            return Err("Go publication needs a valid prepared entry.");
        }
        Ok(Self {
            service,
            environment,
            incarnation,
            entry,
        })
    }

    pub(super) fn allows_scope(&self, scope: &ScopeRow) -> bool {
        self.service == scope.service
            && self.environment == scope.environment
            && self.incarnation == scope.incarnation
    }

    pub(super) fn allows_entry(&self, go: &GoDefinition) -> bool {
        go.entry.as_ref().is_some_and(|entry| {
            entry.package == self.entry.package
                && entry.function == self.entry.function
                && entry.captures.iter().all(|(name, value_type)| {
                    *name == self.entry.argument && *value_type == self.entry.argument_type
                })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::observations::compiler;

    #[test]
    fn only_the_pinned_go_entry_matches_the_catalog() {
        let binary = "ab".repeat(32);
        let catalog = format!(
            r#"{{"binary_sha256":"{binary}","preparation":{{
                "package":"acme.example/checkout/internal/order","function":"quote",
                "argument":"retry","argument_type":"bool"}}}}"#
        );
        let enroll = |binary: &str, catalog: &str, hash: &str| {
            GoPreparedPublication::from_pinned_catalog(
                "checkout".into(),
                "test".into(),
                "one".into(),
                binary,
                hash,
                catalog,
            )
        };
        let hash = hex(digest(&SHA256, catalog.as_bytes()).as_ref());
        assert!(enroll(&"cd".repeat(32), &catalog, &hash).is_err());
        assert!(enroll(&binary, &format!("{catalog} "), &hash).is_err());
        let rule = enroll(&binary, &catalog, &hash).unwrap();
        let document = compiler::compile(include_bytes!(
            "../../../../contracts/sil/examples/compiler-only/go-prepared-entry.json"
        ))
        .unwrap();
        let prepared = |index: usize, version: usize| {
            compiler::prepare(&document.observations[index].versions[version].artifact_json)
                .unwrap()
                .go
                .unwrap()
        };
        assert!(!rule.allows_entry(&prepared(0, 0)));
        let event = prepared(0, 1);
        assert!(rule.allows_entry(&event));
        assert!(!event.counting);
        let preview = prepared(1, 0);
        assert!(rule.allows_entry(&preview));
        assert!(preview.counting);
        assert!(!rule.allows_entry(&GoDefinition {
            entry: None,
            counting: false,
        }));
    }
}
