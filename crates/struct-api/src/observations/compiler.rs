//! The server's use of the SIL compiler, `sil-core`.
//!
//! Compiling can take seconds and many times the document in memory, so callers run it on a
//! blocking thread in one of a few slots that [`super::service::Observations`] keeps. Each
//! compiled Observation is copied into plain values as it is handed over, and a fresh artifact
//! (with new random IDs) is made for each version in case its content is new.

use sil_core::{Diagnostic, Value};

use super::go_publication::{ArgumentType, GoDefinition};
use super::model::{DraftFinding, SilCompilerIdentity, SilDiagnostic};

/// One version as the compiler produced it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompiledVersion {
    /// `sil-normalized/1` as compact JSON: what identity is compared on.
    pub normalized_json: String,
    /// `sha256:` and the hex digest.
    pub content_digest: String,
    /// A `sil-definition/1` artifact with a fresh `def_` ID, stored only when the content is new.
    pub artifact_json: String,
    pub definition_id: String,
    pub output_paths: Vec<String>,
    pub points: Vec<String>,
    pub description: Option<String>,
    pub retire_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompiledObservation {
    pub id: String,
    pub description: String,
    pub enabled: bool,
    pub versions: Vec<CompiledVersion>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompiledDocument {
    pub identity: SilCompilerIdentity,
    pub observations: Vec<CompiledObservation>,
    pub warnings: Vec<DraftFinding>,
}

/// Why compiling did not produce a document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CompileError {
    /// The document is not valid SIL.
    Refused(Vec<SilDiagnostic>),
    /// The compiler failed: no random bytes for a new ID.
    Fault(String),
}

/// The compiler's versions.
pub fn identity() -> SilCompilerIdentity {
    SilCompilerIdentity {
        language_version: sil_core::LANGUAGE_VERSION.to_owned(),
        normalization_version: sil_core::NORMALIZATION_VERSION.to_owned(),
        artifact_format: sil_core::ARTIFACT_FORMAT.to_owned(),
    }
}

pub fn diagnostic(problem: Diagnostic) -> SilDiagnostic {
    SilDiagnostic {
        code: problem.code.as_str().to_owned(),
        stage: problem.stage().as_str().to_owned(),
        message: problem.message,
        path: problem.path,
        line: problem.position.map(|position| position.line as u64),
        column: problem.position.map(|position| position.column as u64),
        offset: problem.position.map(|position| position.offset as u64),
    }
}

fn diagnostics(problems: Vec<Diagnostic>) -> Vec<SilDiagnostic> {
    problems.into_iter().map(diagnostic).collect()
}

/// Run every stage and keep nothing. Returns how many Observations the document has.
pub fn validate(document: &[u8]) -> Result<usize, Vec<SilDiagnostic>> {
    sil_core::compile_document(document, |_| {}).map_err(diagnostics)
}

const INDEX_WARNING: &str = "index_step_requires_sdk";

fn index_warnings(
    observation: &sil_core::CompiledObservation,
) -> impl Iterator<Item = SilDiagnostic> + '_ {
    observation.versions.iter().enumerate().filter_map(|(index, version)| {
        if !version.definition.requirements.capabilities.iter().any(|c| c == "read:index-step") {
            return None;
        }
        Some(SilDiagnostic {
            code: INDEX_WARNING.into(),
            stage: "semantic".into(),
            message: format!(
                "Observation {} version {} uses a list position. Upgrade to an SDK with read:index-step. \
                 Older Python SDKs can skip this Observation even with a fallback (invalid_plan). \
                 Older Node SDKs can use a fallback or report unsupported_capability.",
                observation.id, index + 1
            ),
            path: Some(format!("/observations/{}/versions/{index}/definition", observation.index)),
            line: None,
            column: None,
            offset: None,
        })
    })
}

pub(super) fn validate_with_warnings(
    document: &[u8],
) -> Result<(usize, Vec<SilDiagnostic>), Vec<SilDiagnostic>> {
    let mut warnings = Vec::new();
    let count = sil_core::compile_document(document, |observation| {
        let remaining = sil_core::MAX_WARNINGS - warnings.len();
        warnings.extend(index_warnings(&observation).take(remaining));
    })
    .map_err(diagnostics)?;
    Ok((count, warnings))
}

/// Compile a whole document.
pub fn compile(document: &[u8]) -> Result<CompiledDocument, CompileError> {
    let mut observations = Vec::new();
    let mut warnings = Vec::new();
    let mut fault = None;
    let outcome = sil_core::compile_document(document, |observation| {
        if fault.is_some() {
            return;
        }
        let remaining = sil_core::MAX_WARNINGS - warnings.len();
        warnings.extend(index_warnings(&observation).take(remaining).map(|warning| {
            DraftFinding::new(&warning.code, warning.message, Some(&observation.id))
        }));
        let mut versions = Vec::with_capacity(observation.versions.len());
        for version in observation.versions {
            let definition = version.definition;
            let artifact = match definition.new_artifact() {
                Ok(artifact) => artifact,
                Err(error) => {
                    fault = Some(format!("no random bytes for a new ID: {error}"));
                    return;
                }
            };
            versions.push(CompiledVersion {
                normalized_json: definition.normalized.to_json(),
                content_digest: definition.content_digest.clone(),
                artifact_json: artifact.to_value().to_json(),
                definition_id: artifact.definition_id,
                output_paths: definition.output_paths.clone(),
                points: definition.requirements.points.clone(),
                description: version.description,
                retire_at: version.retire_at,
            });
        }
        observations.push(CompiledObservation {
            id: observation.id,
            description: observation.description,
            enabled: observation.enabled,
            versions,
        });
    });
    if let Some(fault) = fault {
        return Err(CompileError::Fault(fault));
    }
    outcome.map_err(|problems| CompileError::Refused(diagnostics(problems)))?;
    Ok(CompiledDocument {
        identity: identity(),
        observations,
        warnings,
    })
}

pub(super) struct PreparedPublicationDefinition {
    pub signature: sil_core::PreparedDefinition,
    pub go: Option<GoDefinition>,
    pub is_rust: bool,
    pub ruby_gem_sha256: Option<String>,
}

/// Revalidate an immutable stored artifact with current policy, keeping its IDs.
pub(super) fn prepare(
    artifact_json: &str,
) -> Result<PreparedPublicationDefinition, Vec<SilDiagnostic>> {
    let raw = artifact_json.as_bytes();
    let signature = sil_core::prepare_definition(raw).map_err(diagnostics)?;
    let artifact = sil_core::parse(raw).map_err(|error| vec![diagnostic(error)])?;
    let runtime = member(&artifact, "requirements").and_then(|value| member(value, "runtime"));
    let go = if matches!(runtime, Some(Value::String(name)) if name == "go") {
        Some(go_definition(&artifact).ok_or_else(|| {
            vec![diagnostic(Diagnostic {
                code: sil_core::Code::InvalidDefinitionArtifact,
                message: "A stored Go definition lacks its prepared entry.".into(),
                path: Some("/definition".into()),
                position: None,
            })]
        })?)
    } else {
        None
    };
    let ruby_gem_sha256 = if matches!(runtime, Some(Value::String(name)) if name == "ruby") {
        let digest = ["definition", "target", "source_proof", "gem_sha256"]
            .into_iter()
            .try_fold(&artifact, member)
            .and_then(string)
            .ok_or_else(|| {
                vec![diagnostic(Diagnostic {
                    code: sil_core::Code::InvalidDefinitionArtifact,
                    message: "A stored Ruby definition lacks its gem fingerprint.".into(),
                    path: Some("/definition/target/source_proof/gem_sha256".into()),
                    position: None,
                })]
            })?;
        Some(digest.to_owned())
    } else {
        None
    };
    Ok(PreparedPublicationDefinition {
        signature,
        go,
        is_rust: matches!(runtime, Some(Value::String(name)) if name == "rust"),
        ruby_gem_sha256,
    })
}

fn string(value: &Value) -> Option<&str> {
    match value {
        Value::String(text) => Some(text),
        _ => None,
    }
}

fn go_definition(artifact: &Value) -> Option<GoDefinition> {
    let definition = member(artifact, "definition")?;
    let target = member(definition, "target")?;
    let captures = match member(definition, "capture") {
        None => Vec::new(),
        Some(Value::Object(fields)) => fields
            .iter()
            .map(|(_, field)| {
                let Value::Array(steps) = member(member(field, "read")?, "steps")? else {
                    return None;
                };
                let [Value::Array(step)] = steps.as_slice() else {
                    return None;
                };
                let [_, Value::String(argument)] = step.as_slice() else {
                    return None;
                };
                let kind = match string(member(field, "type")?)? {
                    "bool" => ArgumentType::Bool,
                    "int" => ArgumentType::Int,
                    _ => return None,
                };
                Some((argument.clone(), kind))
            })
            .collect::<Option<Vec<_>>>()?,
        _ => return None,
    };
    Some(GoDefinition {
        package: string(member(target, "module")?)?.to_owned(),
        function: string(member(target, "symbol")?)?.to_owned(),
        captures,
        counting: member(member(definition, "emit")?, "metrics").is_some(),
    })
}

/// The checks across a whole configuration, one Observation at a time. Discard after a refusal.
#[derive(Default)]
pub struct ConfigurationCheck(sil_core::ConfigurationIndex);

impl ConfigurationCheck {
    pub fn check(
        &mut self,
        observation_id: &str,
        enabled: bool,
        definitions: &[&sil_core::PreparedDefinition],
    ) -> Result<(), Vec<SilDiagnostic>> {
        self.0
            .check_observation(observation_id, enabled, definitions)
            .map_err(diagnostics)
    }
}

fn member<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
    match value {
        Value::Object(object) => object.get(key),
        _ => None,
    }
}

/// Whether a stored artifact holds exactly this normalized definition.
///
/// Compares the `definition` and `language_version` members by value with their numbers' types
/// kept, so equal digests are never trusted on their own and `1` never matches `1.0`. The runtime
/// is part of identity, so the normalized `runtime` must be the one the artifact requires.
pub fn same_definition_content(normalized_json: &str, stored_artifact_json: &str) -> bool {
    let (Ok(normalized), Ok(stored)) = (
        sil_core::parse(normalized_json.as_bytes()),
        sil_core::parse(stored_artifact_json.as_bytes()),
    ) else {
        return false;
    };
    for key in ["definition", "language_version"] {
        match (member(&normalized, key), member(&stored, key)) {
            (Some(mine), Some(theirs)) if mine == theirs => {}
            _ => return false,
        }
    }
    let runtime = member(&normalized, "runtime");
    let required = member(&stored, "requirements").and_then(|r| member(r, "runtime"));
    matches!((runtime, required), (Some(Value::String(a)), Some(Value::String(b))) if a == b)
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) const DOCUMENT: &str = r#"{
        "version": "0.1.0", "runtime": "python",
        "observations": [{
            "id": "job.done", "description": "When a job finishes",
            "versions": [{"definition": {
                "target": {"module": "acme.jobs", "symbol": "run"},
                "at": {"event": "return"},
                "capture": {"status": {"read": "result", "type": "int"}},
                "emit": {"event": {"name": "job.done", "attributes": {"job.status": {"field": "status"}}}}
            }}]
        }]
    }"#;

    #[test]
    fn index_warnings_are_bounded_and_do_not_hide_later_errors() {
        let observations: Vec<_> = (0..=sil_core::MAX_WARNINGS)
            .map(|index| {
                format!(
                    r#"{{"id":"job{index}","description":"Job","versions":[{{"definition":{{
                "target":{{"module":"jobs","symbol":"run"}},"at":{{"event":"return"}},
                "capture":{{"id":{{"read":"result[0].id","type":"int"}}}},
                "emit":{{"event":{{"name":"done"}}}}}}}}]}}"#
                )
            })
            .collect();
        let document = format!(
            r#"{{"version":"0.1.0","runtime":"python","observations":[{}]}}"#,
            observations.join(",")
        );
        let (count, warnings) = validate_with_warnings(document.as_bytes()).unwrap();
        assert_eq!(count, observations.len());
        assert_eq!(warnings.len(), sil_core::MAX_WARNINGS);
        assert_eq!(
            compile(document.as_bytes()).unwrap().warnings.len(),
            sil_core::MAX_WARNINGS
        );

        let invalid = document.replace(observations.last().unwrap(), "{}");
        let problems = validate_with_warnings(invalid.as_bytes()).unwrap_err();
        assert!(!problems.is_empty());
        assert!(problems.iter().all(|problem| problem.code != INDEX_WARNING));
    }

    #[test]
    fn compiles_a_document_with_fresh_artifacts() {
        let compiled = compile(DOCUMENT.as_bytes()).expect("the document compiles");
        assert_eq!(compiled.identity, identity());
        let [observation] = compiled.observations.as_slice() else {
            panic!("one observation")
        };
        assert_eq!(observation.id, "job.done");
        assert!(observation.enabled);
        let version = &observation.versions[0];
        assert!(version.definition_id.starts_with("def_"));
        assert!(version.content_digest.starts_with("sha256:"));
        assert_eq!(version.output_paths, vec!["/emit/event".to_string()]);
        assert_eq!(version.points, vec!["return".to_string()]);
        assert!(same_definition_content(
            &version.normalized_json,
            &version.artifact_json
        ));
        let again = compile(DOCUMENT.as_bytes()).unwrap();
        assert_ne!(
            again.observations[0].versions[0].definition_id,
            version.definition_id
        );
        assert_eq!(
            again.observations[0].versions[0].content_digest,
            version.content_digest
        );
        prepare(&version.artifact_json).expect("a fresh artifact prepares");
    }

    #[test]
    fn a_refused_document_has_diagnostics_with_stages() {
        let CompileError::Refused(problems) = compile(b"{\"version\": ").unwrap_err() else {
            panic!("refused")
        };
        assert_eq!(problems[0].stage, "parse");
        assert!(problems[0].line.is_some());
        assert_eq!(validate(b"[]").unwrap_err()[0].stage, "schema");
        assert_eq!(validate(DOCUMENT.as_bytes()), Ok(1));
    }

    #[test]
    fn content_compares_by_typed_value_and_runtime() {
        let normalized = r#"{"normalization":"sil-normalized/1","language_version":"0.1.0","runtime":"python","definition":{"a":1}}"#;
        let stored = r#"{"definition":{"a":1},"language_version":"0.1.0","requirements":{"runtime":"python"}}"#;
        assert!(same_definition_content(normalized, stored));
        assert!(!same_definition_content(
            normalized,
            &stored.replace("{\"a\":1}", "{\"a\":1.0}")
        ));
        assert!(!same_definition_content(
            normalized,
            &stored.replace("\"python\"}", "\"node\"}")
        ));
    }
}
