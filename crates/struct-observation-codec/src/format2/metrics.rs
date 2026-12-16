//! The built-in self-metric definitions: the SDK's own counters, with the names, units and
//! attributes of its former private OpenTelemetry meter `struct.observations`. The SDK sends
//! them as native metric points under these, and the consumer's metric path resolves their
//! definitions without a lookup.
//!
//! All are delta counters with string point attributes. `error.type` is sent `missing` when
//! there was no error, so the series has no `error.type`, as today. An entry for any of them
//! carries [`super::health::BINDING`], which the rebuild ignores. Rebuilt, their points go under
//! the scope [`SCOPE_NAME`], as the former private meter's did, whatever the batch's scope is.

use std::sync::LazyLock;

use crate::{MetricDefinition, ValueType};

/// The instrumentation scope self-metric points are rebuilt under: the former private meter's.
pub const SCOPE_NAME: &str = "struct.observations";

const COMPONENT: [(&str, ValueType); 3] = [
    ("otel.component.type", ValueType::String),
    ("otel.component.name", ValueType::String),
    ("error.type", ValueType::String),
];
const ERROR: [(&str, ValueType); 1] = [("error.type", ValueType::String)];

/// A built-in's name, unit and point attributes.
type BuiltIn = (
    &'static str,
    &'static str,
    &'static [(&'static str, ValueType)],
);

/// Every built-in, in a fixed order.
const BUILT_INS: [BuiltIn; 11] = [
    (
        "otel.sdk.processor.log.processed",
        "{log_record}",
        &COMPONENT,
    ),
    ("otel.sdk.exporter.log.exported", "{log_record}", &COMPONENT),
    ("otel.sdk.processor.span.processed", "{span}", &COMPONENT),
    ("otel.sdk.exporter.span.exported", "{span}", &COMPONENT),
    ("struct.capture.eligible", "{capture}", &[]),
    ("struct.capture.matched", "{capture}", &[]),
    ("struct.capture.admitted", "{capture}", &[]),
    ("struct.capture.refused", "{capture}", &ERROR),
    ("struct.capture.policy_unproven", "{check}", &[]),
    ("struct.capture.context_unproven", "{event}", &[]),
    ("struct.capture.context_empty", "{event}", &[]),
];

static DEFINITIONS: LazyLock<Vec<MetricDefinition>> = LazyLock::new(|| {
    BUILT_INS
        .iter()
        .map(|(name, unit, fields)| MetricDefinition::built_in(name, unit, fields))
        .collect()
});

/// Every built-in self-metric definition, in a fixed order.
pub fn all() -> &'static [MetricDefinition] {
    &DEFINITIONS
}

/// The built-in self-metric definition with this name, if there is one.
pub fn named(name: &str) -> Option<&'static MetricDefinition> {
    all().iter().find(|definition| definition.name() == name)
}

/// The built-in self-metric definition with this encoding ID, if it is one.
pub fn builtin(encoding_id: &[u8; 32]) -> Option<&'static MetricDefinition> {
    all()
        .iter()
        .find(|definition| definition.encoding_id() == *encoding_id)
}

/// Whether `definition` is one of the built-ins.
pub(crate) fn is_builtin(definition: &MetricDefinition) -> bool {
    builtin(&definition.encoding_id()).is_some()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Instrument;

    #[test]
    fn the_built_ins_are_valid_distinct_delta_counters() {
        let mut ids: Vec<[u8; 32]> = all().iter().map(MetricDefinition::encoding_id).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), BUILT_INS.len());
        for definition in all() {
            assert_eq!(definition.instrument(), Instrument::Counter);
            assert_eq!(
                MetricDefinition::from_json(definition.canonical_bytes()).as_ref(),
                Ok(definition)
            );
            assert_eq!(builtin(&definition.encoding_id()), Some(definition));
        }
        assert_eq!(
            named("struct.capture.refused").map(|d| d.fields().len()),
            Some(1)
        );
        assert_eq!(builtin(&[0; 32]), None);
    }
}
