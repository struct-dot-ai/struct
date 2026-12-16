//! The diagnostics catalog. Code strings are a contract: callers and the `sil-contracts` fixtures
//! match on them, so a code is never renamed or reused for another meaning.

use std::fmt;

/// The stage that produced a diagnostic. Each [`Code`] belongs to exactly one stage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Stage {
    /// The bytes aren't strict JSON, or they exceed a parser bound.
    Parse,
    /// The JSON doesn't have the structure the SIL schema requires.
    Schema,
    /// The structure is right, but the document breaks a rule the schema can't express.
    Semantic,
}

impl Stage {
    /// The stage name used in `examples/invalid/cases.json`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Stage::Parse => "parse",
            Stage::Schema => "schema",
            Stage::Semantic => "semantic",
        }
    }
}

/// Whether a diagnostic refuses the input.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Severity {
    /// The input is refused.
    Error,
    /// The input is accepted, but the author should look again.
    Warning,
}

impl Severity {
    /// The severity's name: `error` or `warning`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Severity::Error => "error",
            Severity::Warning => "warning",
        }
    }
}

/// Why a document was refused, or, for a warning, what its author should look at again.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Code {
    /// The bytes aren't well-formed JSON.
    InvalidJson,
    /// An object repeats a key, compared after escapes are decoded.
    DuplicateKey,
    /// `NaN`, `Infinity`, an integer outside signed 64 bits, or a number too large for a double.
    NonJsonNumber,
    /// The input is larger than the limit of the function reading it, or the fields outside
    /// `observations` are larger than [`crate::MAX_OBSERVATION_BYTES`].
    DocumentTooLarge,
    /// One item of `observations` is larger than [`crate::MAX_OBSERVATION_BYTES`].
    ObservationTooLarge,
    /// Arrays and objects nest deeper than [`crate::MAX_DEPTH`].
    NestingTooDeep,
    /// The document doesn't match `schema/sil-0.1.0.schema.json`.
    JsonSchema,
    /// A stored definition has an unsupported version, noncanonical content or a wrong digest.
    InvalidDefinitionArtifact,
    /// A read string isn't in the read grammar: no calls, operators or other Python.
    UnsupportedRead,
    /// A read's `[...]` holds something other than one quoted string.
    LiteralStringKeyRequired,
    /// `args`, `locals` or `start` isn't followed by `['name']`.
    NamedBindingRequired,
    /// An `exception` read isn't `.type`, `.is_cancellation`, `.message` or `.stacktrace`.
    UnsupportedExceptionRead,
    /// `duration_s` or `duration_ns` is followed by a step.
    IntrinsicHasNoChildren,
    /// A read has more than [`crate::MAX_READ_STEPS`] steps after its root.
    PathLimit,
    /// `result` is read somewhere other than `return`.
    ResultUnavailableInPhase,
    /// `exception` is read somewhere other than `unwind` or `except`.
    ExceptionUnavailableInPhase,
    /// A duration is read somewhere other than a rule at the end of a tracked operation.
    DurationUnavailableInPhase,
    /// `duration_s` is captured as anything but `float`.
    DurationRequiresFloatSeconds,
    /// `duration_ns` is captured as anything but `int`.
    DurationRequiresIntegerNanoseconds,
    /// `start['name']` is read outside a rule, or names no start capture.
    UnknownStartCapture,
    /// `{"field": name}` names a capture this phase can't see.
    UnknownField,
    /// A rule's capture reuses the name of a start capture.
    CaptureShadowsStart,
    /// Captures depend on each other in a cycle.
    CaptureCycle,
    /// A literal read doesn't match its capture's declared type exactly.
    LiteralTypeMismatch,
    /// A comparison mixes types, or orders something that isn't a number.
    ConditionTypeMismatch,
    /// A tracked operation's start and end don't pair up, or a rule uses `after` with no operation
    /// when the tracked operation starts at `enter`.
    InvalidPairBoundaries,
    /// `span_update` targets `observation` in a definition that creates no span.
    NoOwnedSpan,
    /// A span rename can't be a non-empty string.
    SpanNameRequiresString,
    /// A span status description goes with a code other than `error`, or can't be a string.
    InvalidStatusDescription,
    /// An event requires a capture its attributes don't use.
    RequiresNotSelected,
    /// A metric's value isn't a number, or a capture declared as a number.
    MetricRequiresNumber,
    /// A counter or histogram has a negative literal value.
    NegativeMeasurement,
    /// An authored name starts with `struct.` or `otel.`.
    ReservedName,
    /// A definition is over [`crate::MAX_DEFINITION_BYTES`] as compact JSON.
    DefinitionTooLarge,
    /// A description is over [`crate::MAX_DESCRIPTION_BYTES`] of UTF-8.
    DescriptionTooLong,
    /// `retire_at` isn't a real UTC date and time.
    InvalidRetirementTimestamp,
    /// An observation offers more than [`crate::MAX_VERSIONS`] versions.
    CandidateLimit,
    /// A document has more than [`crate::MAX_OBSERVATIONS`] observations.
    TooManyObservations,
    /// Two observations have the same `id`.
    DuplicateObservationId,
    /// Two enabled observations both create a span on one target.
    SpanConflict,
    /// A definition reads more than [`crate::MAX_READ_INPUTS`] distinct values from the running code.
    ReadInputLimit,
    /// The conditions at one execution point take more than [`crate::MAX_CONDITION_OPERATIONS`] operations.
    ConditionOperationLimit,
    /// A condition or a choice between reads nests deeper than [`crate::MAX_EXPRESSION_DEPTH`].
    ExpressionDepthLimit,
    /// A tracked operation has more than [`crate::MAX_RULES`] rules.
    RuleLimit,
    /// One trigger emits more than [`crate::MAX_OUTPUTS`] outputs.
    OutputLimit,
    /// A span or span update adds more than [`crate::MAX_LINKS`] links.
    LinkLimit,
    /// Two metrics with one name differ in instrument or unit.
    MetricConflict,
    /// A configuration has more than [`crate::MAX_METRIC_NAMES`] metric names.
    TooManyMetricNames,
    /// A warning, never a refusal: an authored name is in an OpenTelemetry namespace, so it should only be used with its standard meaning.
    StandardName,
    /// The document's runtime can't do what a definition asks: a target module written for another
    /// runtime, or, on Node, an interior point or a `locals` read.
    UnsupportedOnRuntime,
}

impl Code {
    /// Every code in the catalog.
    pub const ALL: &'static [Code] = &[
        Code::InvalidJson,
        Code::DuplicateKey,
        Code::NonJsonNumber,
        Code::DocumentTooLarge,
        Code::ObservationTooLarge,
        Code::NestingTooDeep,
        Code::JsonSchema,
        Code::InvalidDefinitionArtifact,
        Code::UnsupportedRead,
        Code::LiteralStringKeyRequired,
        Code::NamedBindingRequired,
        Code::UnsupportedExceptionRead,
        Code::IntrinsicHasNoChildren,
        Code::PathLimit,
        Code::ResultUnavailableInPhase,
        Code::ExceptionUnavailableInPhase,
        Code::DurationUnavailableInPhase,
        Code::DurationRequiresFloatSeconds,
        Code::DurationRequiresIntegerNanoseconds,
        Code::UnknownStartCapture,
        Code::UnknownField,
        Code::CaptureShadowsStart,
        Code::CaptureCycle,
        Code::LiteralTypeMismatch,
        Code::ConditionTypeMismatch,
        Code::InvalidPairBoundaries,
        Code::NoOwnedSpan,
        Code::SpanNameRequiresString,
        Code::InvalidStatusDescription,
        Code::RequiresNotSelected,
        Code::MetricRequiresNumber,
        Code::NegativeMeasurement,
        Code::ReservedName,
        Code::DefinitionTooLarge,
        Code::DescriptionTooLong,
        Code::InvalidRetirementTimestamp,
        Code::CandidateLimit,
        Code::TooManyObservations,
        Code::DuplicateObservationId,
        Code::SpanConflict,
        Code::ReadInputLimit,
        Code::ConditionOperationLimit,
        Code::ExpressionDepthLimit,
        Code::RuleLimit,
        Code::OutputLimit,
        Code::LinkLimit,
        Code::MetricConflict,
        Code::TooManyMetricNames,
        Code::StandardName,
        Code::UnsupportedOnRuntime,
    ];

    /// The stable string for this code.
    pub const fn as_str(self) -> &'static str {
        match self {
            Code::InvalidJson => "invalid_json",
            Code::DuplicateKey => "duplicate_key",
            Code::NonJsonNumber => "non_json_number",
            Code::DocumentTooLarge => "document_too_large",
            Code::ObservationTooLarge => "observation_too_large",
            Code::NestingTooDeep => "nesting_too_deep",
            Code::JsonSchema => "json_schema",
            Code::InvalidDefinitionArtifact => "invalid_definition_artifact",
            Code::UnsupportedRead => "unsupported_read",
            Code::LiteralStringKeyRequired => "literal_string_key_required",
            Code::NamedBindingRequired => "named_binding_required",
            Code::UnsupportedExceptionRead => "unsupported_exception_read",
            Code::IntrinsicHasNoChildren => "intrinsic_has_no_children",
            Code::PathLimit => "path_limit",
            Code::ResultUnavailableInPhase => "result_unavailable_in_phase",
            Code::ExceptionUnavailableInPhase => "exception_unavailable_in_phase",
            Code::DurationUnavailableInPhase => "duration_unavailable_in_phase",
            Code::DurationRequiresFloatSeconds => "duration_requires_float_seconds",
            Code::DurationRequiresIntegerNanoseconds => "duration_requires_integer_nanoseconds",
            Code::UnknownStartCapture => "unknown_start_capture",
            Code::UnknownField => "unknown_field",
            Code::CaptureShadowsStart => "capture_shadows_start",
            Code::CaptureCycle => "capture_cycle",
            Code::LiteralTypeMismatch => "literal_type_mismatch",
            Code::ConditionTypeMismatch => "condition_type_mismatch",
            Code::InvalidPairBoundaries => "invalid_pair_boundaries",
            Code::NoOwnedSpan => "no_owned_span",
            Code::SpanNameRequiresString => "span_name_requires_string",
            Code::InvalidStatusDescription => "invalid_status_description",
            Code::RequiresNotSelected => "requires_not_selected",
            Code::MetricRequiresNumber => "metric_requires_number",
            Code::NegativeMeasurement => "negative_measurement",
            Code::ReservedName => "reserved_name",
            Code::DefinitionTooLarge => "definition_too_large",
            Code::DescriptionTooLong => "description_too_long",
            Code::InvalidRetirementTimestamp => "invalid_retirement_timestamp",
            Code::CandidateLimit => "candidate_limit",
            Code::TooManyObservations => "too_many_observations",
            Code::DuplicateObservationId => "duplicate_observation_id",
            Code::SpanConflict => "span_conflict",
            Code::ReadInputLimit => "read_input_limit",
            Code::ConditionOperationLimit => "condition_operation_limit",
            Code::ExpressionDepthLimit => "expression_depth_limit",
            Code::RuleLimit => "rule_limit",
            Code::OutputLimit => "output_limit",
            Code::LinkLimit => "link_limit",
            Code::MetricConflict => "metric_conflict",
            Code::TooManyMetricNames => "too_many_metric_names",
            Code::StandardName => "standard_name",
            Code::UnsupportedOnRuntime => "unsupported_on_runtime",
        }
    }

    /// Whether this code refuses the input. Only [`Code::StandardName`] doesn't.
    pub const fn severity(self) -> Severity {
        match self {
            Code::StandardName => Severity::Warning,
            _ => Severity::Error,
        }
    }

    /// The stage this code belongs to.
    pub const fn stage(self) -> Stage {
        match self {
            Code::InvalidJson
            | Code::DuplicateKey
            | Code::NonJsonNumber
            | Code::DocumentTooLarge
            | Code::ObservationTooLarge
            | Code::NestingTooDeep => Stage::Parse,
            Code::JsonSchema | Code::InvalidDefinitionArtifact => Stage::Schema,
            Code::UnsupportedRead
            | Code::LiteralStringKeyRequired
            | Code::NamedBindingRequired
            | Code::UnsupportedExceptionRead
            | Code::IntrinsicHasNoChildren
            | Code::PathLimit
            | Code::ResultUnavailableInPhase
            | Code::ExceptionUnavailableInPhase
            | Code::DurationUnavailableInPhase
            | Code::DurationRequiresFloatSeconds
            | Code::DurationRequiresIntegerNanoseconds
            | Code::UnknownStartCapture
            | Code::UnknownField
            | Code::CaptureShadowsStart
            | Code::CaptureCycle
            | Code::LiteralTypeMismatch
            | Code::ConditionTypeMismatch
            | Code::InvalidPairBoundaries
            | Code::NoOwnedSpan
            | Code::SpanNameRequiresString
            | Code::InvalidStatusDescription
            | Code::RequiresNotSelected
            | Code::MetricRequiresNumber
            | Code::NegativeMeasurement
            | Code::ReservedName
            | Code::DefinitionTooLarge
            | Code::DescriptionTooLong
            | Code::InvalidRetirementTimestamp
            | Code::CandidateLimit
            | Code::TooManyObservations
            | Code::DuplicateObservationId
            | Code::SpanConflict
            | Code::ReadInputLimit
            | Code::ConditionOperationLimit
            | Code::ExpressionDepthLimit
            | Code::RuleLimit
            | Code::OutputLimit
            | Code::LinkLimit
            | Code::MetricConflict
            | Code::TooManyMetricNames
            | Code::StandardName
            | Code::UnsupportedOnRuntime => Stage::Semantic,
        }
    }
}

/// Where in the input a parse problem is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Position {
    /// 1-based line.
    pub line: usize,
    /// 1-based column, counted in characters.
    pub column: usize,
    /// 0-based byte offset.
    pub offset: usize,
}

impl Position {
    /// Work out the line and column of a byte offset. The input may not be valid UTF-8 past
    /// `offset`, so this only looks at the bytes before it.
    pub(crate) fn at(input: &[u8], offset: usize) -> Self {
        let before = &input[..offset.min(input.len())];
        let line_start = before
            .iter()
            .rposition(|byte| *byte == b'\n')
            .map_or(0, |newline| newline + 1);
        let is_character_start = |byte: &&u8| (**byte & 0xC0) != 0x80;
        Position {
            line: before.iter().filter(|byte| **byte == b'\n').count() + 1,
            column: before[line_start..]
                .iter()
                .filter(is_character_start)
                .count()
                + 1,
            offset,
        }
    }
}

/// One reason a document was refused, or, for a [`Severity::Warning`], something its author should
/// look at again in an accepted document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagnostic {
    /// The stable code.
    pub code: Code,
    /// A description for the author. Wording may change; match on [`Diagnostic::code`].
    pub message: String,
    /// JSON pointer to the value, for schema and semantic problems. The empty string is the root. A key
    /// over 64 characters is shortened with `…`, so such a pointer won't resolve.
    pub path: Option<String>,
    /// Where in the input, for parse problems.
    pub position: Option<Position>,
}

impl Diagnostic {
    /// The stage that produced this diagnostic.
    pub const fn stage(&self) -> Stage {
        self.code.stage()
    }

    /// Whether this refuses the input or only warns.
    pub const fn severity(&self) -> Severity {
        self.code.severity()
    }
}

impl fmt::Display for Diagnostic {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}: ", self.code.as_str())?;
        if let Some(path) = &self.path {
            let shown = if path.is_empty() { "/" } else { path };
            write!(formatter, "at {shown}: ")?;
        }
        if let Some(position) = &self.position {
            write!(
                formatter,
                "line {} column {}: ",
                position.line, position.column
            )?;
        }
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for Diagnostic {}

/// Shorten text from a document before it goes in a diagnostic, so one huge key can't produce a
/// huge diagnostic.
pub(crate) fn excerpt(text: &str) -> String {
    const MAX_CHARACTERS: usize = 64;
    match text.char_indices().nth(MAX_CHARACTERS) {
        Some((end, _)) => format!("{}…", &text[..end]),
        None => text.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn position_counts_lines_and_characters() {
        let input = "é\nab€c".as_bytes();
        let offset = input.len() - 1;
        let position = Position::at(input, offset);
        assert_eq!((position.line, position.column), (2, 4));
    }

    #[test]
    fn excerpt_keeps_short_text_and_cuts_long_text_on_a_character() {
        assert_eq!(excerpt("short"), "short");
        let long = "€".repeat(100);
        assert_eq!(excerpt(&long), format!("{}…", "€".repeat(64)));
    }

    #[test]
    fn display_names_the_code_and_where() {
        let diagnostic = |path: Option<&str>, position| Diagnostic {
            code: Code::JsonSchema,
            message: "why".to_owned(),
            path: path.map(str::to_owned),
            position,
        };
        assert_eq!(
            diagnostic(Some(""), None).to_string(),
            "json_schema: at /: why"
        );
        assert_eq!(
            diagnostic(Some("/a/0"), None).to_string(),
            "json_schema: at /a/0: why"
        );
        let position = Position::at(b"\n ", 2);
        assert_eq!(
            diagnostic(None, Some(position)).to_string(),
            "json_schema: line 2 column 2: why"
        );
    }

    #[test]
    fn code_strings_are_stable() {
        let strings: Vec<_> = Code::ALL.iter().map(|code| code.as_str()).collect();
        assert_eq!(
            strings,
            [
                "invalid_json",
                "duplicate_key",
                "non_json_number",
                "document_too_large",
                "observation_too_large",
                "nesting_too_deep",
                "json_schema",
                "invalid_definition_artifact",
                "unsupported_read",
                "literal_string_key_required",
                "named_binding_required",
                "unsupported_exception_read",
                "intrinsic_has_no_children",
                "path_limit",
                "result_unavailable_in_phase",
                "exception_unavailable_in_phase",
                "duration_unavailable_in_phase",
                "duration_requires_float_seconds",
                "duration_requires_integer_nanoseconds",
                "unknown_start_capture",
                "unknown_field",
                "capture_shadows_start",
                "capture_cycle",
                "literal_type_mismatch",
                "condition_type_mismatch",
                "invalid_pair_boundaries",
                "no_owned_span",
                "span_name_requires_string",
                "invalid_status_description",
                "requires_not_selected",
                "metric_requires_number",
                "negative_measurement",
                "reserved_name",
                "definition_too_large",
                "description_too_long",
                "invalid_retirement_timestamp",
                "candidate_limit",
                "too_many_observations",
                "duplicate_observation_id",
                "span_conflict",
                "read_input_limit",
                "condition_operation_limit",
                "expression_depth_limit",
                "rule_limit",
                "output_limit",
                "link_limit",
                "metric_conflict",
                "too_many_metric_names",
                "standard_name",
                "unsupported_on_runtime",
            ]
        );
    }
}
