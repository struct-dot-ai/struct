//! The two built-in health definitions. The SDK sends Observation health in the native queue as
//! ordinary event records under these, and the consumer knows them without a lookup.
//!
//! - [`condition`]: one record per condition: its Observation ID (empty when the condition is
//!   the process's, not one Observation's), condition key, coarse reason, detailed code, process
//!   sequence and overflow count.
//! - [`representative_id`]: one record per representative Observation ID of a condition (up to
//!   32), naming the condition key and process sequence it belongs to.
//!
//! An entry for either carries [`BINDING`], which the rebuild ignores. Their encoding IDs are
//! the SHA-256 of their canonical JSON, as for any definition. A stored definition's ID differs
//! because the server mints its `definition_id` (`def_…`), never `struct.builtin.*`. Rebuilt, a
//! record of either gets `struct.observations.stream_id` (the batch's stream ID: each SDK start
//! and each re-armed fork has its own) in place of the binding attributes, and a condition's
//! severity comes from its reason ([`severity`]).
//!
//! [`all`] lists every built-in event definition: these two and the preview coverage receipt
//! ([`super::preview::receipt`]). [`builtin`] finds one of them by encoding ID, and the rebuild
//! treats a record of any of them as described here.

use std::sync::LazyLock;

use crate::{Binding, EncodingDefinition, FieldValue, Severity, Value, ValueType};

/// The rebuilt event name of a condition record.
pub const CONDITION_EVENT_NAME: &str = "struct.observations.health";
/// The rebuilt event name of a representative ID record.
pub const REPRESENTATIVE_ID_EVENT_NAME: &str = "struct.observations.health.representative_id";
/// The attribute a rebuilt health record carries the batch's stream ID in, as 32 lowercase hex
/// characters.
pub const STREAM_ID: &str = "struct.observations.stream_id";
/// The reason a condition record carries when the condition has cleared.
pub const RECOVERED: &str = "recovered";

/// The binding an entry of a built-in definition carries: no Observation, no code location.
pub const BINDING: Binding<'static> = Binding {
    observation_id: "",
    overlay_id: None,
    publication_revision: 0,
    code_function_name: None,
    code_file_path: None,
    code_line_number: None,
};

/// The condition record's field holding the reason.
const REASON_FIELD: usize = 2;

static CONDITION: LazyLock<EncodingDefinition> = LazyLock::new(|| {
    EncodingDefinition::built_in(
        "struct.builtin.health.condition",
        "struct.builtin.health",
        CONDITION_EVENT_NAME,
        Severity::Warn,
        &[
            ("struct.observations.observation_id", ValueType::String),
            ("struct.observations.condition_key", ValueType::String),
            ("struct.observations.reason", ValueType::String),
            ("struct.observations.code", ValueType::String),
            ("struct.observations.process_sequence", ValueType::Int),
            ("struct.observations.overflow_count", ValueType::Int),
        ],
    )
});

static REPRESENTATIVE_ID: LazyLock<EncodingDefinition> = LazyLock::new(|| {
    EncodingDefinition::built_in(
        "struct.builtin.health.representative_id",
        "struct.builtin.health",
        REPRESENTATIVE_ID_EVENT_NAME,
        Severity::Info,
        &[
            ("struct.observations.condition_key", ValueType::String),
            ("struct.observations.process_sequence", ValueType::Int),
            ("struct.observations.observation_id", ValueType::String),
        ],
    )
});

/// One record per condition. Fields, in order: `struct.observations.observation_id` (string),
/// `struct.observations.condition_key` (string), `struct.observations.reason` (string),
/// `struct.observations.code` (string), `struct.observations.process_sequence` (int),
/// `struct.observations.overflow_count` (int).
pub fn condition() -> &'static EncodingDefinition {
    &CONDITION
}

/// One record per representative ID. Fields, in order: `struct.observations.condition_key`
/// (string), `struct.observations.process_sequence` (int), `struct.observations.observation_id`
/// (string).
pub fn representative_id() -> &'static EncodingDefinition {
    &REPRESENTATIVE_ID
}

/// Every built-in event definition: the health condition, the representative ID and the preview
/// coverage receipt. The consumer knows each without a lookup.
pub fn all() -> [&'static EncodingDefinition; 3] {
    [condition(), representative_id(), super::preview::receipt()]
}

/// The built-in event definition with this encoding ID, if it is one.
pub fn builtin(encoding_id: &[u8; 32]) -> Option<&'static EncodingDefinition> {
    all()
        .into_iter()
        .find(|definition| definition.encoding_id() == *encoding_id)
}

/// The severity a rebuilt record gets. A condition's comes from its reason: INFO when it has
/// recovered or ended as asked (`recovered`, `stopped`, `expired`, as the SDK's health records
/// have always been marked), WARN otherwise, including when the reason is missing. Any other
/// definition keeps its own.
pub fn severity(definition: &EncodingDefinition, fields: &[FieldValue<'_>]) -> Severity {
    if definition.encoding_id() != condition().encoding_id() {
        return definition.severity();
    }
    match fields.get(REASON_FIELD) {
        Some(FieldValue::Value(Value::Str(RECOVERED | "stopped" | "expired"))) => Severity::Info,
        _ => Severity::Warn,
    }
}

/// Whether `definition` is one of the built-ins.
pub(crate) fn is_builtin(definition: &EncodingDefinition) -> bool {
    builtin(&definition.encoding_id()).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_built_ins_are_valid_definitions() {
        for definition in all() {
            let parsed = EncodingDefinition::from_json(definition.canonical_bytes()).unwrap();
            assert_eq!(&parsed, definition);
        }
    }

    #[test]
    fn the_built_ins_parse_and_differ() {
        assert_ne!(condition().encoding_id(), representative_id().encoding_id());
        assert_eq!(condition().event_name(), CONDITION_EVENT_NAME);
        assert_eq!(
            representative_id().event_name(),
            REPRESENTATIVE_ID_EVENT_NAME
        );
        for definition in all() {
            assert_eq!(builtin(&definition.encoding_id()), Some(definition));
        }
        let ids: std::collections::HashSet<_> = all()
            .iter()
            .map(|definition| definition.encoding_id())
            .collect();
        assert_eq!(ids.len(), all().len());
        assert_eq!(builtin(&[0; 32]), None);
    }
}
