//! The built-in preview coverage receipt. This definition lets an SDK report coverage per preview
//! and process stream as an ordinary event record under [`receipt`]; SDK receipt sending is not
//! implemented here. The consumer knows the definition without a lookup, as it knows the health
//! definitions.
//!
//! An entry for it carries [`super::health::BINDING`], which the rebuild ignores. Rebuilt, a
//! receipt gets [`super::health::STREAM_ID`] in place of the binding attributes and is always
//! INFO.

use std::sync::LazyLock;

use crate::{EncodingDefinition, Severity, ValueType};

/// The rebuilt event name of a receipt.
pub const RECEIPT_EVENT_NAME: &str = "struct.observations.preview.receipt";

static RECEIPT: LazyLock<EncodingDefinition> = LazyLock::new(|| {
    EncodingDefinition::built_in(
        "struct.builtin.preview.receipt",
        "struct.builtin.preview",
        RECEIPT_EVENT_NAME,
        Severity::Info,
        &[
            ("struct.observations.preview_id", ValueType::String),
            ("struct.observations.config_revision", ValueType::Int),
            ("struct.observations.state", ValueType::String),
            ("struct.observations.reason", ValueType::String),
            ("struct.observations.code", ValueType::String),
            ("struct.observations.covered_from_unix_ms", ValueType::Int),
            ("struct.observations.covered_to_unix_ms", ValueType::Int),
            ("struct.observations.matches", ValueType::Int),
            ("struct.observations.hook_calls", ValueType::Int),
            (
                "struct.observations.unavailable_observations",
                ValueType::Int,
            ),
            ("struct.observations.receipt_sequence", ValueType::Int),
            ("struct.observations.final", ValueType::Bool),
        ],
    )
});

/// One record per receipt. Fields, in order: `struct.observations.preview_id` (string),
/// `struct.observations.config_revision` (int), `struct.observations.state` (string),
/// `struct.observations.reason` (string), `struct.observations.code` (string),
/// `struct.observations.covered_from_unix_ms` (int), `struct.observations.covered_to_unix_ms`
/// (int), `struct.observations.matches` (int), `struct.observations.hook_calls` (int),
/// `struct.observations.unavailable_observations` (int),
/// `struct.observations.receipt_sequence` (int), `struct.observations.final` (bool).
pub fn receipt() -> &'static EncodingDefinition {
    &RECEIPT
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format2::health;

    #[test]
    fn the_receipt_has_its_published_encoding_id() {
        assert_eq!(
            receipt().encoding_id_hex(),
            "7d1bd66fb23317da0ac64b2cb4a1807af456757659b6284acd5d59024acb9db6"
        );
        assert_eq!(receipt().event_name(), RECEIPT_EVENT_NAME);
        assert_eq!(receipt().severity(), Severity::Info);
        let parsed = EncodingDefinition::from_json(receipt().canonical_bytes()).unwrap();
        assert_eq!(&parsed, receipt());
        assert_eq!(health::builtin(&receipt().encoding_id()), Some(receipt()));
    }
}
