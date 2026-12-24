//! Structural selection: which offered version of an Observation this process can install.
//!
//! Each Observation offers up to four versions in priority order, each a normalized SIL
//! definition. Versions match by structure, not by runtime values or a release fingerprint. A
//! version binds when its target names exactly one plain function in a loaded module, every
//! execution point it uses is one this release supports, and every `args['name']` and
//! `locals['name']` it reads names a parameter or local of that function. Interior points also
//! need exact source proof, which stays in Python (`source_proof.py`) and is asked for through
//! [`Prover`].
//!
//! Nothing here installs anything, raises into the host, or runs Python except through the
//! prover the caller hands in.
#![forbid(unsafe_code)]

use std::collections::BTreeSet;
use std::sync::{Arc, OnceLock};

use serde_json::{Map, Value};

/// Function boundaries need structural proof only; interior points add source proof.
const SUPPORTED_POINTS: [&str; 3] = ["enter", "return", "unwind"];
/// The interior events, as `source_proof.INTERIOR_EVENTS` names them.
pub const INTERIOR_EVENTS: [&str; 4] = ["except", "before", "after", "location"];
/// `co_flags`: generator and async generator, both refused for interior points.
const GENERATORS: i32 = 0x20 | 0x200;

/// What this process has loaded at a target, as discovery found it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum State {
    Function,
    /// The module isn't imported yet, or a name on the way isn't defined yet.
    Pending,
    Ambiguous,
    Unsupported,
    Fault,
}

/// A function's parameter and local names, read once by a look and shared by every copy of
/// its facts, so selecting from them copies nothing. Lookups are binary searches.
#[derive(Debug, Default)]
pub struct Names {
    /// In declaration order.
    pub parameters: Vec<String>,
    /// Sorted, each once. Parameters are locals too.
    pub locals: Vec<String>,
    /// Some real name couldn't be read, so a name missing above may still exist.
    pub unreadable_parameters: bool,
    pub unreadable_locals: bool,
    /// `parameters`, sorted, for lookups.
    sorted_parameters: Vec<String>,
}

impl Names {
    pub fn new(
        parameters: Vec<String>,
        mut locals: Vec<String>,
        unreadable_parameters: bool,
        unreadable_locals: bool,
    ) -> Self {
        locals.sort_unstable();
        locals.dedup();
        let mut sorted_parameters = parameters.clone();
        sorted_parameters.sort_unstable();
        Self {
            parameters,
            locals,
            unreadable_parameters,
            unreadable_locals,
            sorted_parameters,
        }
    }

    pub fn has_parameter(&self, name: &str) -> bool {
        self.sorted_parameters
            .binary_search_by(|known| known.as_str().cmp(name))
            .is_ok()
    }

    pub fn has_local(&self, name: &str) -> bool {
        self.locals
            .binary_search_by(|known| known.as_str().cmp(name))
            .is_ok()
    }
}

/// No names: what every target but a function has.
pub fn no_names() -> Arc<Names> {
    static NONE: OnceLock<Arc<Names>> = OnceLock::new();
    Arc::clone(NONE.get_or_init(|| Arc::new(Names::default())))
}

/// A fixed reason code and explanation safe for health, unlike local discovery prose.
pub type TargetDetail = (&'static str, &'static str);

#[derive(Clone, Debug)]
pub struct Facts {
    pub state: State,
    pub detail: Option<String>,
    pub target_detail: Option<TargetDetail>,
    pub names: Arc<Names>,
    pub kind: Option<&'static str>,
    pub qualname: Option<String>,
    pub filename: Option<String>,
    pub first_line: Option<i32>,
    /// The code object's address and `co_version`, the same pair only while the same code
    /// object is installed at the target. Meaningless outside this process.
    pub code_generation: Option<(usize, u32)>,
    /// False for what an earlier pass found, kept because this pass didn't reach the target.
    pub current: bool,
    pub flags: i32,
    /// A verified standard-library context manager, described by the generator it wraps.
    pub scope: bool,
}

impl Facts {
    pub fn without(state: State, detail: Option<String>) -> Self {
        Self {
            state,
            detail,
            target_detail: None,
            names: no_names(),
            kind: None,
            qualname: None,
            filename: None,
            first_line: None,
            code_generation: None,
            current: true,
            flags: 0,
            scope: false,
        }
    }
}

/// A value the SIL parser read, as `serde_json` holds it. Its floats are finite, and its nesting is
/// bounded by `sil_core::MAX_DEPTH`.
pub fn from_sil(value: &sil_core::Value) -> serde_json::Value {
    use serde_json::Value;
    match value {
        sil_core::Value::Null => Value::Null,
        sil_core::Value::Bool(flag) => Value::Bool(*flag),
        sil_core::Value::Int(number) => Value::from(*number),
        sil_core::Value::Float(number) => serde_json::Number::from_f64(*number)
            .map(Value::Number)
            .unwrap_or(Value::Null),
        sil_core::Value::String(text) => Value::String(text.clone()),
        sil_core::Value::Array(items) => Value::Array(items.iter().map(from_sil).collect()),
        sil_core::Value::Object(object) => Value::Object(
            object
                .iter()
                .map(|(key, item)| (key.to_owned(), from_sil(item)))
                .collect(),
        ),
    }
}

/// What one normalized definition needs from loaded code.
#[derive(Clone, Debug, PartialEq)]
pub struct Requirements {
    pub module: String,
    pub symbol: String,
    pub points: BTreeSet<String>,
    /// The first key of each `args[...]` and `locals[...]` read.
    pub arguments: BTreeSet<String>,
    pub locals: BTreeSet<String>,
}

/// An offered version, read once per definition.
#[derive(Debug)]
pub struct Version {
    pub needs: Requirements,
    pub has_start: bool,
    /// The definition's `at`, as JSON, for interior proof.
    pub at: Option<String>,
    /// The runtime the artifact is for (`requirements.runtime`), when it was read from a whole
    /// artifact with [`artifact_requirements`]. An artifact that names none is a Python one.
    /// [`select_for_runtime`] refuses a version for another runtime.
    pub runtime: Option<String>,
}

/// The runtime an artifact that names none is for: artifacts compiled before definitions carried
/// their runtime are Python's.
pub const PYTHON: &str = "python";

impl Version {
    /// Whether a process of `runtime` can run it at all. A version whose artifact requires another
    /// runtime never binds there, so nothing looks up or indexes its target.
    pub fn runs_on(&self, runtime: &str) -> bool {
        self.runtime.as_deref().unwrap_or(PYTHON) == runtime
    }
}

/// A version that couldn't be read: malformed, which reading it again won't change.
#[derive(Clone, Copy, Debug)]
pub struct Unreadable;

pub type Offered = Result<Arc<Version>, Unreadable>;

type Malformed = &'static str;

fn object(value: Option<&Value>) -> Result<&Map<String, Value>, Malformed> {
    match value {
        Some(Value::Object(map)) => Ok(map),
        _ => Err("expected an object"),
    }
}

/// `value.get(key)`, treating JSON `null` as Python's `None`.
fn field<'a>(value: &'a Map<String, Value>, key: &str) -> Option<&'a Value> {
    value.get(key).filter(|v| !v.is_null())
}

/// Read what a normalized definition needs. An error is a malformed definition.
pub fn requirements(definition: &Value) -> Result<Version, Malformed> {
    let definition = object(Some(definition))?;
    let target = object(definition.get("target"))?;
    let (Some(Value::String(module)), Some(Value::String(symbol))) =
        (target.get("module"), target.get("symbol"))
    else {
        return Err("the definition has no target");
    };
    let mut points = BTreeSet::new();
    let mut phases = vec![definition];
    let start = field(definition, "start");
    if let Some(start) = start {
        phases.push(object(Some(start))?);
    }
    match definition.get("on") {
        None => {}
        Some(Value::Array(rules)) => {
            for rule in rules {
                phases.push(object(Some(rule))?);
            }
        }
        Some(_) => return Err("`on` isn't a list"),
    }
    if let Some(end) = field(definition, "end") {
        let Some(Value::Array(events)) = object(Some(end))?.get("events") else {
            return Err("`end.events` isn't a list of names");
        };
        for event in events {
            let Value::String(event) = event else {
                return Err("`end.events` isn't a list of names");
            };
            points.insert(event.clone());
        }
    }
    let mut arguments = BTreeSet::new();
    let mut locals = BTreeSet::new();
    for phase in phases {
        if let Some(at) = field(phase, "at") {
            let Some(Value::String(event)) = object(Some(at))?.get("event") else {
                return Err("a point has no event");
            };
            points.insert(event.clone());
        }
        let mut reads: Vec<Option<&Value>> = vec![phase.get("when")];
        let captures = match phase.get("capture") {
            None => None,
            capture => Some(object(capture)?),
        };
        for capture in captures.into_iter().flat_map(Map::values) {
            reads.push(object(Some(capture))?.get("read"));
        }
        let emit = match phase.get("emit") {
            None => None,
            emit => Some(object(emit)?),
        };
        match emit.and_then(|emit| emit.get("metrics")) {
            None => {}
            Some(Value::Array(metrics)) => {
                for metric in metrics {
                    reads.push(object(Some(metric))?.get("when"));
                }
            }
            Some(_) => return Err("`emit.metrics` isn't a list"),
        }
        for read in reads.into_iter().flatten() {
            collect_bindings(read, &mut arguments, &mut locals)?;
        }
    }
    if points.is_empty() {
        return Err("the definition has no execution point");
    }
    Ok(Version {
        needs: Requirements {
            module: module.clone(),
            symbol: symbol.clone(),
            points,
            arguments,
            locals,
        },
        // Python's `"start" in definition`: the key, even holding null.
        has_start: definition.contains_key("start"),
        at: field(definition, "at").map(Value::to_string),
        runtime: None,
    })
}

/// [`requirements`] of a whole `sil-definition/1` artifact, with the runtime it is for. An artifact
/// with no `requirements.runtime` is read as its definition alone (a Python artifact).
pub fn artifact_requirements(artifact: &Value) -> Result<Version, Malformed> {
    let artifact = object(Some(artifact))?;
    let mut version = requirements(
        artifact
            .get("definition")
            .ok_or("the artifact has no definition")?,
    )?;
    version.runtime = match artifact
        .get("requirements")
        .and_then(Value::as_object)
        .and_then(|requirements| requirements.get("runtime"))
    {
        None => None,
        Some(Value::String(runtime)) => Some(runtime.clone()),
        Some(_) => return Err("`requirements.runtime` isn't a name"),
    };
    Ok(version)
}

/// The names `args` and `locals` reads bind to, anywhere in a read or condition. Neither holds an
/// attribute map, so a `root` beside `steps` is always a parsed read.
fn collect_bindings(
    value: &Value,
    arguments: &mut BTreeSet<String>,
    locals: &mut BTreeSet<String>,
) -> Result<(), Malformed> {
    match value {
        Value::Object(map) => {
            if let (Some(Value::String(root)), Some(Value::Array(steps))) =
                (map.get("root"), map.get("steps"))
            {
                if root == "args" || root == "locals" {
                    let name = match steps.first() {
                        Some(Value::Array(first)) => match first.as_slice() {
                            [Value::String(kind), Value::String(name)] if kind == "key" => name,
                            _ => {
                                return Err("an `args` or `locals` read doesn't start with a name")
                            }
                        },
                        _ => return Err("an `args` or `locals` read doesn't start with a name"),
                    };
                    if root == "args" {
                        arguments.insert(name.clone());
                    } else {
                        locals.insert(name.clone());
                    }
                }
                return Ok(());
            }
            for inner in map.values() {
                collect_bindings(inner, arguments, locals)?;
            }
            Ok(())
        }
        Value::Array(items) => {
            for inner in items {
                collect_bindings(inner, arguments, locals)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// A version's state in a report. A version below the selected one is `not_considered`: not
/// chosen, which doesn't make it incompatible or safe to retire.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Candidacy {
    Selected,
    Pending,
    Incompatible,
    NotConsidered,
}

impl Candidacy {
    pub fn as_str(self) -> &'static str {
        match self {
            Candidacy::Selected => "selected",
            Candidacy::Pending => "pending",
            Candidacy::Incompatible => "incompatible",
            Candidacy::NotConsidered => "not_considered",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Candidate {
    pub index: usize,
    pub state: Candidacy,
    pub code: Option<&'static str>,
    /// Prose for a person, never a contract.
    pub detail: Option<String>,
    pub target_detail: Option<TargetDetail>,
}

/// `selected`, `pending`, `unavailable`, `stopped` or `no_offered_version`.
#[derive(Clone, Debug)]
pub struct Report {
    pub outcome: &'static str,
    pub selected_index: Option<usize>,
    /// For `pending` and `unavailable`: `pending_import`, or the highest-priority version's reason.
    pub code: Option<&'static str>,
    pub candidates: Vec<Candidate>,
    /// The selected version's target.
    pub target: Option<Facts>,
}

impl Report {
    fn bare(outcome: &'static str, code: Option<&'static str>) -> Self {
        Self {
            outcome,
            selected_index: None,
            code,
            candidates: Vec::new(),
            target: None,
        }
    }
}

/// What the source prover found for an interior candidate.
pub enum Proof {
    Proved,
    /// A completed refusal: lasting. The reason as `source_proof` names it.
    Refused(String),
    /// The code changed since the look, or proving failed for a reason that says nothing
    /// lasting (out of memory, a host audit hook): select again.
    Transient,
}

pub trait Prover {
    fn prove(&mut self, module: &str, symbol: &str, code: (usize, u32), at: &str) -> Proof;
}

/// A prover for tests that offer no interior points: every proof is transient.
#[cfg(any(test, feature = "test-support"))]
pub struct NoProver;

#[cfg(any(test, feature = "test-support"))]
impl Prover for NoProver {
    fn prove(&mut self, _: &str, _: &str, _: (usize, u32), _: &str) -> Proof {
        Proof::Transient
    }
}

type Checked = (
    Candidacy,
    Option<&'static str>,
    Option<String>,
    Option<TargetDetail>,
);

fn check(needs: &Requirements, facts: &Facts, interior: bool) -> Checked {
    if !interior {
        if let Some(point) = needs
            .points
            .iter()
            .find(|point| !SUPPORTED_POINTS.contains(&point.as_str()))
        {
            return (
                Candidacy::Incompatible,
                Some("unsupported_capability"),
                Some(format!(
                    "execution point `{point}` needs source proof, which this release doesn't have"
                )),
                None,
            );
        }
    }
    match facts.state {
        State::Pending => {
            return (
                Candidacy::Pending,
                Some("pending_import"),
                facts.detail.clone(),
                None,
            )
        }
        State::Ambiguous => {
            return (
                Candidacy::Incompatible,
                Some("operation_ambiguous"),
                facts.detail.clone(),
                facts.target_detail,
            )
        }
        State::Unsupported => {
            return (
                Candidacy::Incompatible,
                Some("unsupported_capability"),
                facts.detail.clone(),
                facts.target_detail,
            )
        }
        State::Fault => {
            return (
                Candidacy::Incompatible,
                Some("install_failed"),
                facts.detail.clone(),
                None,
            )
        }
        State::Function => {}
    }
    let names = &facts.names;
    for (kind, wanted, unreadable, known) in [
        (
            "parameter",
            &needs.arguments,
            names.unreadable_parameters,
            Names::has_parameter as fn(&Names, &str) -> bool,
        ),
        (
            "local",
            &needs.locals,
            names.unreadable_locals,
            Names::has_local as fn(&Names, &str) -> bool,
        ),
    ] {
        let Some(missing) = wanted.iter().find(|name| !known(names, name)) else {
            continue;
        };
        if unreadable {
            return (
                Candidacy::Incompatible,
                Some("unsupported_capability"),
                Some(format!(
                    "`{}` has a {kind} name over 4 KiB or with no UTF-8 form, so `{missing}` \
                     can't be checked",
                    needs.symbol
                )),
                None,
            );
        }
        return (
            Candidacy::Incompatible,
            Some("parameter_not_found"),
            Some(format!("`{}` has no {kind} `{missing}`", needs.symbol)),
            None,
        );
    }
    (Candidacy::Selected, None, None, None)
}

fn is_interior(point: &str) -> bool {
    INTERIOR_EVENTS.contains(&point)
}

/// Choose the first offered version that binds, given `facts(module, symbol)`.
///
/// `moved` collects the indexes of versions whose reading, checking or proof learned nothing
/// lasting (a fault, the code changing under an interior proof), which the caller should select
/// again. Malformed definitions and completed proof refusals are lasting and not collected.
pub fn select(
    enabled: bool,
    versions: &[Offered],
    facts: impl FnMut(&str, &str) -> Facts,
    prover: &mut dyn Prover,
    moved: &mut Vec<usize>,
) -> Report {
    select_for_runtime(
        Some(PYTHON),
        enabled,
        versions,
        facts,
        &|_| Ok(()),
        prover,
        moved,
    )
}

/// [`select`] for a process of one runtime: a version for another runtime is incompatible
/// (`unsupported_capability`) and never looked up. A version whose artifact names no runtime is
/// Python's. `None` checks no runtime. CPython's [`select`] checks for `python`.
/// `capable(index)` is the caller's check that it can bind that version's outputs at all; a
/// refusal is incompatible (`unsupported_capability`, with the reason as its detail), so a later
/// version is tried.
pub fn select_for_runtime(
    runtime: Option<&str>,
    enabled: bool,
    versions: &[Offered],
    mut facts: impl FnMut(&str, &str) -> Facts,
    capable: &dyn Fn(usize) -> Result<(), &'static str>,
    prover: &mut dyn Prover,
    moved: &mut Vec<usize>,
) -> Report {
    if !enabled {
        return Report::bare("stopped", None);
    }
    if versions.is_empty() {
        return Report::bare("no_offered_version", None);
    }
    let mut candidates: Vec<Candidate> = Vec::with_capacity(versions.len());
    for (index, version) in versions.iter().enumerate() {
        // The caller's capability check, once per readable version.
        let refusal = version.as_ref().ok().and_then(|_| capable(index).err());
        let mut target_detail = None;
        let (state, code, detail, target) = match version {
            Err(Unreadable) => (
                Candidacy::Incompatible,
                Some("install_failed"),
                Some("the definition couldn't be checked".to_owned()),
                None,
            ),
            Ok(_) if refusal.is_some() => (
                Candidacy::Incompatible,
                Some("unsupported_capability"),
                Some(format!(
                    "this runtime can't capture the definition's outputs yet ({})",
                    refusal.unwrap_or_default()
                )),
                None,
            ),
            Ok(version) if runtime.is_some_and(|runtime| !version.runs_on(runtime)) => {
                // A definition for another runtime never binds here, and its target isn't looked
                // up: a Node module path names nothing a Python process can import.
                (
                    Candidacy::Incompatible,
                    Some("unsupported_capability"),
                    Some(format!(
                        "the definition is for runtime `{}`, not `{}`",
                        version.runtime.as_deref().unwrap_or(PYTHON),
                        runtime.unwrap_or_default()
                    )),
                    None,
                )
            }
            Ok(version) => {
                let needs = &version.needs;
                let target = facts(&needs.module, &needs.symbol);
                let interior = needs.points.iter().any(|point| is_interior(point));
                let (mut state, mut code, mut detail, diagnostic) = check(needs, &target, interior);
                target_detail = diagnostic;
                let mut target = Some(target);
                if state == Candidacy::Selected && interior {
                    let facts = target.as_ref();
                    let generators = facts.is_some_and(|t| t.flags & GENERATORS != 0);
                    let generation = facts.and_then(|t| t.code_generation);
                    match (generation, &version.at) {
                        (Some(generation), Some(at))
                            if !version.has_start
                                && needs.points.iter().all(|point| is_interior(point))
                                && !generators =>
                        {
                            match prover.prove(&needs.module, &needs.symbol, generation, at) {
                                Proof::Proved => {}
                                Proof::Refused(reason) => {
                                    code = Some(match reason.as_str() {
                                        "operation_ambiguous" => "operation_ambiguous",
                                        "unsupported_capability" | "limit_exceeded" => {
                                            "unsupported_capability"
                                        }
                                        _ => "source_code_mismatch",
                                    });
                                    state = Candidacy::Incompatible;
                                    detail = Some(reason);
                                }
                                Proof::Transient => {
                                    moved.push(index);
                                    state = Candidacy::Incompatible;
                                    code = Some("install_failed");
                                    detail = Some("the definition couldn't be checked".to_owned());
                                    target = None;
                                }
                            }
                        }
                        _ => {
                            state = Candidacy::Incompatible;
                            code = Some("unsupported_capability");
                            detail = Some(if generators {
                                "interior points inside generators aren't captured".to_owned()
                            } else {
                                "interior pairs require lifetime support".to_owned()
                            });
                        }
                    }
                }
                (state, code, detail, target)
            }
        };
        candidates.push(Candidate {
            index,
            state,
            code,
            detail,
            target_detail,
        });
        if state == Candidacy::Selected {
            candidates.extend(
                (index.saturating_add(1)..versions.len()).map(|lower| Candidate {
                    index: lower,
                    state: Candidacy::NotConsidered,
                    code: None,
                    detail: None,
                    target_detail: None,
                }),
            );
            return Report {
                outcome: "selected",
                selected_index: Some(index),
                code: None,
                candidates,
                target,
            };
        }
    }
    if candidates.iter().any(|c| c.state == Candidacy::Pending) {
        return Report {
            outcome: "pending",
            selected_index: None,
            code: Some("pending_import"),
            candidates,
            target: None,
        };
    }
    let code = candidates.first().and_then(|c| c.code);
    Report {
        outcome: "unavailable",
        selected_index: None,
        code,
        candidates,
        target: None,
    }
}

/// The report for an Observation whose selection itself failed: every caller selects again.
pub fn failed() -> Report {
    Report::bare("unavailable", Some("install_failed"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_process_of_one_runtime_refuses_a_version_for_another_and_binds_the_next() {
        let artifact = |runtime: &str| {
            json!({
                "definition": {"target": {"module": "app", "symbol": "run"}, "at": {"event": "enter"},
                               "capture": {}, "emit": {}},
                "requirements": {"runtime": runtime, "points": ["enter"], "read_roots": []},
            })
        };
        let versions: Vec<Offered> = ["python", "node"]
            .iter()
            .map(|runtime| Ok(Arc::new(artifact_requirements(&artifact(runtime)).unwrap())))
            .collect();
        let function = |_: &str, _: &str| Facts {
            state: State::Function,
            ..Facts::without(State::Function, None)
        };
        let mut moved = Vec::new();
        let report = select_for_runtime(
            Some("node"),
            true,
            &versions,
            function,
            &|_| Ok(()),
            &mut NoProver,
            &mut moved,
        );
        assert_eq!(report.outcome, "selected");
        assert_eq!(report.selected_index, Some(1));
        assert_eq!(report.candidates[0].state, Candidacy::Incompatible);
        assert_eq!(report.candidates[0].code, Some("unsupported_capability"));
        // A version the caller can't bind is incompatible with its reason, and the next is tried.
        let node: Vec<Offered> = (0..2)
            .map(|_| Ok(Arc::new(artifact_requirements(&artifact("node")).unwrap())))
            .collect();
        let report = select_for_runtime(
            Some("node"),
            true,
            &node,
            function,
            &|index| {
                if index == 0 {
                    Err("an output kind")
                } else {
                    Ok(())
                }
            },
            &mut NoProver,
            &mut moved,
        );
        assert_eq!(report.selected_index, Some(1));
        assert_eq!(report.candidates[0].state, Candidacy::Incompatible);
        assert_eq!(report.candidates[0].code, Some("unsupported_capability"));
        assert!(report.candidates[0]
            .detail
            .as_deref()
            .is_some_and(|detail| detail.contains("an output kind")));
        // CPython's selection binds the Python version and refuses the Node one.
        let report = select(true, &versions, function, &mut NoProver, &mut moved);
        assert_eq!(report.selected_index, Some(0));
        let node_first: Vec<Offered> = versions.iter().rev().cloned().collect();
        let report = select(true, &node_first, function, &mut NoProver, &mut moved);
        assert_eq!(report.selected_index, Some(1));
        assert_eq!(report.candidates[0].code, Some("unsupported_capability"));
        // An artifact that names no runtime is a Python one: Node refuses it.
        let mut nameless = artifact("node");
        nameless["requirements"]
            .as_object_mut()
            .unwrap()
            .remove("runtime");
        let nameless: Vec<Offered> = vec![Ok(Arc::new(artifact_requirements(&nameless).unwrap()))];
        let report = select_for_runtime(
            Some("node"),
            true,
            &nameless,
            function,
            &|_| Ok(()),
            &mut NoProver,
            &mut moved,
        );
        assert_eq!(report.selected_index, None);
        let report = select(true, &nameless, function, &mut NoProver, &mut moved);
        assert_eq!(report.selected_index, Some(0));
    }

    fn read(root: &str, key: &str) -> Value {
        json!({"root": root, "steps": [["key", key]]})
    }

    fn version(symbol: &str, capture: Value) -> Offered {
        let definition = json!({
            "target": {"module": "app", "symbol": symbol},
            "at": {"event": "return"},
            "capture": capture,
        });
        requirements(&definition)
            .map(Arc::new)
            .map_err(|_| Unreadable)
    }

    fn function(parameters: &[&str]) -> Facts {
        let mut facts = Facts::without(State::Function, None);
        let names: Vec<String> = parameters.iter().map(|p| (*p).to_owned()).collect();
        facts.names = Arc::new(Names::new(names.clone(), names, false, false));
        facts.code_generation = Some((1, 1));
        facts
    }

    #[test]
    fn reads_target_points_and_binding_names_from_every_phase() {
        let definition = json!({
            "target": {"module": "m", "symbol": "f"},
            "start": {"at": {"event": "enter"}, "capture": {"a": {"read": read("args", "x")}}},
            "end": {"events": ["return", "unwind"]},
            "on": [{"at": {"event": "return"}, "when": {"op": "eq", "left": read("locals", "y")}}],
            "emit": {"metrics": [{"when": read("args", "z")}]},
        });
        let version = requirements(&definition).unwrap();
        assert_eq!(version.needs.module, "m");
        assert_eq!(
            version.needs.points.iter().collect::<Vec<_>>(),
            ["enter", "return", "unwind"]
        );
        assert_eq!(
            version.needs.arguments.iter().collect::<Vec<_>>(),
            ["x", "z"]
        );
        assert_eq!(version.needs.locals.iter().collect::<Vec<_>>(), ["y"]);
        assert!(version.has_start);
    }

    #[test]
    fn anything_but_a_normalized_definition_is_refused() {
        for broken in [
            json!([]),
            json!({"target": {}}),
            json!({"target": {"module": "m", "symbol": "f"}}),
            json!({"target": {"module": "m", "symbol": "f"}, "on": {}}),
            json!({"target": {"module": "m", "symbol": "f"}, "at": {"event": "return"},
                   "capture": {"x": {"read": {"root": "args", "steps": []}}}}),
        ] {
            assert!(requirements(&broken).is_err(), "{broken}");
        }
    }

    #[test]
    fn the_first_version_that_binds_wins_and_lower_ones_are_not_considered() {
        let versions = [
            version("f", json!({"a": {"read": read("args", "missing")}})),
            version("f", json!({"a": {"read": read("args", "x")}})),
            version("f", json!({})),
        ];
        let mut moved = Vec::new();
        let report = select(
            true,
            &versions,
            |_, _| function(&["x"]),
            &mut NoProver,
            &mut moved,
        );
        assert_eq!(
            (report.outcome, report.selected_index),
            ("selected", Some(1))
        );
        let states: Vec<_> = report
            .candidates
            .iter()
            .map(|c| (c.state, c.code))
            .collect();
        assert_eq!(
            states,
            [
                (Candidacy::Incompatible, Some("parameter_not_found")),
                (Candidacy::Selected, None),
                (Candidacy::NotConsidered, None),
            ]
        );
        assert!(moved.is_empty());
    }

    #[test]
    fn pending_wins_over_incompatible_and_unavailable_reports_the_first_reason() {
        let versions = [version("f", json!({})), version("g", json!({}))];
        let report = select(
            true,
            &versions,
            |_, symbol| {
                if symbol == "f" {
                    Facts::without(State::Ambiguous, None)
                } else {
                    Facts::without(State::Pending, None)
                }
            },
            &mut NoProver,
            &mut Vec::new(),
        );
        assert_eq!(
            (report.outcome, report.code),
            ("pending", Some("pending_import"))
        );
        let report = select(
            true,
            &versions,
            |_, symbol| {
                Facts::without(
                    if symbol == "f" {
                        State::Ambiguous
                    } else {
                        State::Unsupported
                    },
                    None,
                )
            },
            &mut NoProver,
            &mut Vec::new(),
        );
        assert_eq!(
            (report.outcome, report.code),
            ("unavailable", Some("operation_ambiguous"))
        );
    }

    #[test]
    fn a_name_that_may_be_unreadable_is_unsupported_not_missing() {
        let versions = [version("f", json!({"a": {"read": read("args", "x")}}))];
        let mut facts = function(&[]);
        facts.names = Arc::new(Names::new(Vec::new(), Vec::new(), true, false));
        let report = select(
            true,
            &versions,
            |_, _| facts.clone(),
            &mut NoProver,
            &mut Vec::new(),
        );
        assert_eq!(report.code, Some("unsupported_capability"));
    }

    #[test]
    fn stopped_empty_and_unreadable_versions() {
        let mut moved = Vec::new();
        assert_eq!(
            select(false, &[], |_, _| function(&[]), &mut NoProver, &mut moved).outcome,
            "stopped"
        );
        assert_eq!(
            select(true, &[], |_, _| function(&[]), &mut NoProver, &mut moved).outcome,
            "no_offered_version"
        );
        let versions = [Err(Unreadable), version("f", json!({}))];
        let report = select(
            true,
            &versions,
            |_, _| function(&[]),
            &mut NoProver,
            &mut moved,
        );
        assert_eq!(report.selected_index, Some(1));
        assert!(moved.is_empty(), "a malformed version is refused for good");
    }

    struct Answer(Option<&'static str>, bool);

    impl Prover for Answer {
        fn prove(&mut self, _: &str, _: &str, _: (usize, u32), _: &str) -> Proof {
            match (self.0, self.1) {
                (_, true) => Proof::Transient,
                (Some(reason), false) => Proof::Refused(reason.to_owned()),
                (None, false) => Proof::Proved,
            }
        }
    }

    #[test]
    fn interior_points_go_to_the_prover_and_its_answer_decides() {
        let definition = json!({"target": {"module": "app", "symbol": "f"},
                                "at": {"event": "location", "line": 3}});
        let versions = [requirements(&definition)
            .map(Arc::new)
            .map_err(|_| Unreadable)];
        let mut moved = Vec::new();
        let proved = select(
            true,
            &versions,
            |_, _| function(&[]),
            &mut Answer(None, false),
            &mut moved,
        );
        assert_eq!(proved.outcome, "selected");
        let refused = select(
            true,
            &versions,
            |_, _| function(&[]),
            &mut Answer(Some("limit_exceeded"), false),
            &mut moved,
        );
        assert_eq!(refused.code, Some("unsupported_capability"));
        assert!(moved.is_empty());
        let transient = select(
            true,
            &versions,
            |_, _| function(&[]),
            &mut Answer(None, true),
            &mut moved,
        );
        assert_eq!(transient.code, Some("install_failed"));
        assert_eq!(moved, [0]);
        let mut generator = function(&[]);
        generator.flags = 0x20;
        let refused = select(
            true,
            &versions,
            |_, _| generator.clone(),
            &mut Answer(None, false),
            &mut Vec::new(),
        );
        assert_eq!(refused.code, Some("unsupported_capability"));
    }
}
