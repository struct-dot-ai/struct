//! The Python binding to `sil-core`. `struct_sdk_native.sil` is the module to import. It holds the
//! exceptions raised here and reports a missing compiled module.
//!
//! A large document takes tens of seconds to compile, so nothing here holds the GIL while `sil-core`
//! runs. Compiled observations reach Python a chunk at a time, because a whole mask of Python objects
//! would cost many times the document.

#![deny(
    clippy::arithmetic_side_effects,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    clippy::todo,
    clippy::unimplemented,
    clippy::unreachable,
    clippy::unwrap_used
)]

use std::any::Any;

use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;
use pyo3::types::PyList;

use crate::cpython::guard::contain_payload;

/// Why a document or definition was refused. Match on `code`, which is a contract. `message` isn't.
#[pyclass(frozen, get_all, module = "struct_sdk_native._native")]
pub struct Diagnostic {
    code: &'static str,
    stage: &'static str,
    message: String,
    /// A JSON pointer when available. Parse problems usually have a position instead.
    path: Option<String>,
    /// 1-based. `line`, `column` and `offset` are all set or all `None`.
    line: Option<usize>,
    /// 1-based, counted in characters.
    column: Option<usize>,
    /// 0-based, in bytes.
    offset: Option<usize>,
}

#[pymethods]
impl Diagnostic {
    fn __repr__(&self) -> String {
        let at = match (&self.path, self.line, self.column) {
            (Some(path), _, _) => format!(" at {path}"),
            (None, Some(line), Some(column)) => format!(" at {line}:{column}"),
            _ => String::new(),
        };
        format!("<{}{at}: {}>", self.code, self.message)
    }
}

impl From<sil_core::Diagnostic> for Diagnostic {
    fn from(problem: sil_core::Diagnostic) -> Self {
        Diagnostic {
            code: problem.code.as_str(),
            stage: problem.stage().as_str(),
            message: problem.message,
            path: problem.path,
            line: problem.position.map(|position| position.line),
            column: problem.position.map(|position| position.column),
            offset: problem.position.map(|position| position.offset),
        }
    }
}

/// What a definition needs from a process that installs it.
#[pyclass(frozen, get_all, module = "struct_sdk_native._native")]
pub struct Requirements {
    /// The runtime the definition is written for.
    runtime: &'static str,
    points: Vec<String>,
    read_roots: Vec<String>,
    capabilities: Vec<String>,
}

/// A definition that passed every stage, with its identity worked out.
#[pyclass(frozen, module = "struct_sdk_native._native")]
pub struct CompiledDefinition(pub(crate) sil_core::CompiledDefinition);

#[pymethods]
impl CompiledDefinition {
    /// `sil-normalized/1` as compact JSON: one definition has one text, and two different ones never
    /// share it. Compare this text before reusing an ID. Parsed into Python, `1` equals `1.0` and
    /// `0.0` equals `-0.0`, which are different definitions.
    #[getter]
    fn normalized_json(&self, py: Python<'_>) -> PyResult<String> {
        contain_payload(|| self.0.normalized.to_json()).map_err(|panic| fault(py, panic))
    }

    /// `sha256:` and the hex digest. It finds a candidate, and doesn't prove two definitions equal.
    #[getter]
    fn content_digest(&self) -> &str {
        &self.0.content_digest
    }

    /// The runtime the definition is written for, part of its identity.
    #[getter]
    fn runtime(&self) -> &'static str {
        self.0.runtime.as_str()
    }

    #[getter]
    fn requirements(&self) -> Requirements {
        Requirements {
            runtime: self.0.runtime.as_str(),
            points: self.0.requirements.points.clone(),
            read_roots: self.0.requirements.read_roots.clone(),
            capabilities: self.0.requirements.capabilities.clone(),
        }
    }

    /// The action path of each output, sorted, such as `/emit/event`.
    #[getter]
    fn output_paths(&self) -> Vec<String> {
        self.0.output_paths.clone()
    }

    /// Build a `sil-definition/1` artifact with fresh random IDs. Call this only for a definition you
    /// don't already hold, and reuse the existing artifact otherwise.
    fn new_artifact(&self, py: Python<'_>) -> PyResult<DefinitionArtifact> {
        let artifact = contain_payload(|| {
            self.0.new_artifact().map(|artifact| {
                let outputs = artifact
                    .outputs
                    .iter()
                    .map(|output| (output.output_id.clone(), output.action_path.clone()))
                    .collect::<Vec<_>>();
                let json = artifact.to_value().to_json();
                (artifact.definition_id, outputs, json)
            })
        })
        .map_err(|panic| fault(py, panic))?
        .map_err(|error| {
            sil_exception(
                py,
                "SilCompilerFault",
                format!("no random bytes for a new ID: {error}"),
            )
        })?;
        let (definition_id, outputs, artifact_json) = artifact;
        let outputs = outputs
            .into_iter()
            .map(|(output_id, action_path)| {
                Py::new(
                    py,
                    ArtifactOutput {
                        output_id,
                        action_path,
                    },
                )
            })
            .collect::<PyResult<Vec<_>>>()?;
        Ok(DefinitionArtifact {
            definition_id,
            content_digest: self.0.content_digest.clone(),
            outputs,
            artifact_json,
        })
    }
}

/// One output of a definition artifact.
#[pyclass(frozen, get_all, module = "struct_sdk_native._native")]
pub struct ArtifactOutput {
    /// `out_` and 32 hex digits. Opaque.
    output_id: String,
    /// Where the output is in the normalized definition, such as `/emit/metrics/0`.
    action_path: String,
}

/// A `sil-definition/1` artifact.
#[pyclass(frozen, get_all, module = "struct_sdk_native._native")]
pub struct DefinitionArtifact {
    /// `def_` and 32 hex digits. Opaque.
    definition_id: String,
    content_digest: String,
    outputs: Vec<Py<ArtifactOutput>>,
    /// The whole artifact as compact JSON.
    artifact_json: String,
}

/// One offered version of an observation. Descriptions and `retire_at` are outside its identity.
#[pyclass(frozen, get_all, module = "struct_sdk_native._native")]
pub struct CompiledVersion {
    description: Option<String>,
    /// As written.
    retire_at: Option<String>,
    definition: Py<CompiledDefinition>,
}

/// One observation that passed every check so far.
#[pyclass(frozen, get_all, module = "struct_sdk_native._native")]
pub struct CompiledObservation {
    /// Its position in `observations`.
    index: usize,
    id: String,
    description: String,
    /// `False` if the author stopped it.
    enabled: bool,
    /// In priority order.
    versions: Vec<Py<CompiledVersion>>,
}

fn observation_to_python(
    py: Python<'_>,
    observation: sil_core::CompiledObservation,
) -> PyResult<Py<CompiledObservation>> {
    let versions = observation
        .versions
        .into_iter()
        .map(|version| {
            Py::new(
                py,
                CompiledVersion {
                    description: version.description,
                    retire_at: version.retire_at,
                    definition: Py::new(py, CompiledDefinition(version.definition))?,
                },
            )
        })
        .collect::<PyResult<Vec<_>>>()?;
    Py::new(
        py,
        CompiledObservation {
            index: observation.index,
            id: observation.id,
            description: observation.description,
            enabled: observation.enabled,
            versions,
        },
    )
}

/// Runs every stage on a whole document and keeps nothing. Returns how many observations it has.
#[pyfunction]
pub fn sil_validate_document(py: Python<'_>, document: &[u8]) -> PyResult<usize> {
    let outcome = py.detach(|| contain_payload(|| sil_core::compile_document(document, |_| {})));
    refuse(py, outcome.map_err(|panic| fault(py, panic))?)
}

/// Runs every stage on a whole document, handing `on_chunk` a list of up to `chunk_size` compiled
/// observations at a time, in order. Returns how many observations it has.
///
/// Everything handed over is provisional until this returns, because a problem can come after any
/// observation. Only a partial chunk waits for the end, so a document with fewer than `chunk_size`
/// observations is handed over only once it has passed. If `on_chunk` raises, it isn't called again, and that
/// exception is raised when `sil-core` finishes, because `sil-core` can't be stopped part way.
#[pyfunction]
pub fn sil_compile_document(
    py: Python<'_>,
    document: &[u8],
    on_chunk: Py<PyAny>,
    chunk_size: usize,
) -> PyResult<usize> {
    if chunk_size == 0 {
        return Err(PyValueError::new_err("chunk_size must be at least 1"));
    }
    let mut pending = Vec::new();
    let mut failed = None;
    let outcome = py.detach(|| {
        contain_payload(|| {
            let result = sil_core::compile_document(document, |observation| {
                if failed.is_some() {
                    return;
                }
                pending.push(observation);
                if pending.len() >= chunk_size {
                    failed = hand_over(&on_chunk, &mut pending).err();
                }
            });
            if result.is_ok() && failed.is_none() && !pending.is_empty() {
                failed = hand_over(&on_chunk, &mut pending).err();
            }
            result
        })
    });
    if let Some(error) = failed {
        return Err(error);
    }
    refuse(py, outcome.map_err(|panic| fault(py, panic))?)
}

fn hand_over(
    on_chunk: &Py<PyAny>,
    pending: &mut Vec<sil_core::CompiledObservation>,
) -> PyResult<()> {
    let chunk = std::mem::take(pending);
    Python::attach(|py| {
        let chunk = chunk
            .into_iter()
            .map(|observation| observation_to_python(py, observation))
            .collect::<PyResult<Vec<_>>>()?;
        on_chunk.call1(py, (chunk,)).map(drop)
    })
}

/// Compiles one definition for `runtime`, given as JSON, without the checks
/// across observations.
#[pyfunction]
#[pyo3(signature = (definition, runtime = "python"))]
pub fn sil_compile_definition(
    py: Python<'_>,
    definition: &[u8],
    runtime: &str,
) -> PyResult<CompiledDefinition> {
    let Some(runtime) = sil_core::Runtime::parse(runtime) else {
        return Err(PyValueError::new_err(format!(
            "unknown SIL runtime {runtime:?}"
        )));
    };
    let outcome = py.detach(|| {
        contain_payload(|| {
            sil_core::parse(definition)
                .map_err(|problem| vec![problem])
                .and_then(|value| sil_core::compile_definition(&value, runtime))
        })
    });
    refuse(py, outcome.map_err(|panic| fault(py, panic))?).map(CompiledDefinition)
}

/// A compact, current-policy-validated signature. It owns no Python references or capture code.
#[pyclass(frozen, module = "struct_sdk_native._native")]
pub struct PreparedDefinition(sil_core::PreparedDefinition);

/// Prepare immutable stored bytes outside the publication transaction, keeping all stored IDs.
#[pyfunction]
pub fn sil_prepare_definition(py: Python<'_>, artifact: &[u8]) -> PyResult<PreparedDefinition> {
    let outcome = py.detach(|| contain_payload(|| sil_core::prepare_definition(artifact)));
    refuse(py, outcome.map_err(|panic| fault(py, panic))?).map(PreparedDefinition)
}

/// A provisional combined-configuration check; discard after the first refusal.
#[pyclass(module = "struct_sdk_native._native")]
#[derive(Default)]
pub struct ConfigurationIndex(sil_core::ConfigurationIndex);

#[pymethods]
impl ConfigurationIndex {
    #[new]
    fn new() -> Self {
        Self::default()
    }

    fn check_observation(
        &mut self,
        py: Python<'_>,
        id: &str,
        enabled: bool,
        definitions: &Bound<'_, PyList>,
    ) -> PyResult<()> {
        // Bound before extraction, not after allocating a vector sized by the caller.
        if definitions.len() > sil_core::MAX_VERSIONS {
            return Err(PyValueError::new_err(
                "an observation can offer at most four versions",
            ));
        }
        let values = definitions
            .iter()
            .map(|item| {
                item.extract::<PyRef<'_, PreparedDefinition>>()
                    .map(|item| item.0.clone())
                    .map_err(Into::into)
            })
            .collect::<PyResult<Vec<_>>>()?;
        let outcome = py.detach(|| {
            contain_payload(|| {
                self.0
                    .check_observation(id, enabled, &values.iter().collect::<Vec<_>>())
            })
        });
        refuse(py, outcome.map_err(|panic| fault(py, panic))?)
    }
}

fn refuse<T>(py: Python<'_>, outcome: Result<T, Vec<sil_core::Diagnostic>>) -> PyResult<T> {
    outcome.map_err(|problems| {
        let problems: PyResult<Vec<_>> = problems
            .into_iter()
            .map(|problem| Py::new(py, Diagnostic::from(problem)))
            .collect();
        match problems {
            Ok(problems) => sil_exception(py, "SilRefused", problems),
            Err(error) => error,
        }
    })
}

/// An exception from `struct_sdk_native.sil`, or whatever went wrong finding it. Never use
/// `import_exception!` for this: it panics when the lookup fails, and it looks up the class as the
/// exception is raised, where PyO3 turns a panic into aborting the process.
fn sil_exception<'py>(py: Python<'py>, name: &str, argument: impl IntoPyObject<'py>) -> PyErr {
    let built = py
        .import("struct_sdk_native.sil")
        .and_then(|module| module.getattr(name))
        .and_then(|class| class.call1((argument,)));
    match built {
        Ok(exception) => PyErr::from_value(exception),
        Err(error) => error,
    }
}

fn fault(py: Python<'_>, panic: Box<dyn Any + Send>) -> PyErr {
    let reason = panic
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| panic.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("no message");
    sil_exception(
        py,
        "SilCompilerFault",
        format!("sil-core panicked: {reason}"),
    )
}

#[cfg(test)]
#[allow(clippy::expect_used)]
mod tests {
    use super::*;
    use pyo3::exceptions::PyException;

    /// A caught panic becomes the real `SilCompilerFault`, which `except Exception` catches.
    #[test]
    fn a_panic_is_raised_as_the_real_sil_compiler_fault() {
        Python::initialize();
        Python::attach(|py| {
            let source = concat!(env!("CARGO_MANIFEST_DIR"), "/python");
            py.import("sys")
                .and_then(|sys| sys.getattr("path"))
                .and_then(|path| path.call_method1("insert", (0, source)))
                .expect("put the package on sys.path");
            let expected = py
                .import("struct_sdk_native.sil")
                .and_then(|sil| sil.getattr("SilCompilerFault"))
                .expect("import SilCompilerFault");

            let error = fault(py, Box::new("boom"));

            assert!(error.get_type(py).is(&expected));
            assert!(error.is_instance_of::<PyException>(py));
            assert_eq!(error.value(py).to_string(), "sil-core panicked: boom");
        });
    }
}
