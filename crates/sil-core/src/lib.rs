//! `sil-core` is the one compiler for SIL, the JSON language agents use to say what a running
//! service should observe.
//!
//! It has three stages, and then works out each definition's identity:
//!
//! 1. **Parse**: strict JSON, kept with the numeric types it was written in.
//! 2. **Schema**: structure, checked against `sil-contracts`' schema.
//! 3. **Semantic**: everything the schema can't express, within a definition and across observations,
//!    including what the document's runtime can't capture.
//! 4. **Identity**: `sil-normalized/1` with the runtime, its typed digest, requirements and
//!    `sil-definition/1` artifacts.
//!
//! [`compile_document`] runs all of them on a whole document, one observation at a time, so a mask of
//! 100,000 observations doesn't become one tree in memory. [`check_document`] runs only the first
//! two. [`compile_definition`] compiles one parsed definition. [`parse`] reads one small value, and
//! [`validate_schema`] checks a whole document parsed that way.

#![forbid(unsafe_code)]

mod compile;
mod diagnostics;
mod document;
mod json;
mod normalize;
mod publication;
mod read;
mod runtime;
mod rust_profile;
mod schema;
mod semantic;

pub use compile::{compile_definition, compile_document, CompiledObservation, CompiledVersion};
pub use diagnostics::{Code, Diagnostic, Position, Severity, Stage};
pub use document::{check_document, MAX_DOCUMENT_BYTES, MAX_OBSERVATION_BYTES};
pub use json::{parse, Object, Value, MAX_DEPTH, MAX_PARSE_BYTES};
pub use normalize::{
    canonical_bytes, ArtifactOutput, CompiledDefinition, DefinitionArtifact, Requirements,
    ARTIFACT_FORMAT, LANGUAGE_VERSION, NORMALIZATION_VERSION,
};
pub use publication::{
    compile_artifact, compile_parsed_artifact, prepare_definition, ConfigurationIndex,
    PreparedDefinition,
};
pub use read::MAX_READ_STEPS;
pub use runtime::Runtime;
pub use schema::{validate_schema, MAX_SCHEMA_DIAGNOSTICS};
pub use semantic::{
    MAX_CONDITION_OPERATIONS, MAX_DEFINITION_BYTES, MAX_DESCRIPTION_BYTES, MAX_EXPRESSION_DEPTH,
    MAX_LINKS, MAX_METRIC_NAMES, MAX_OBSERVATIONS, MAX_OUTPUTS, MAX_READ_INPUTS, MAX_RULES,
    MAX_SEMANTIC_DIAGNOSTICS, MAX_VERSIONS, MAX_WARNINGS,
};
