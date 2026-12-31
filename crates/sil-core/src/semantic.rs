//! The semantic stage: everything a SIL document can get wrong that the schema can't express.
//!
//! This only runs on values that matched the schema, so a value of the wrong shape can't be a
//! document's fault. Reading one still mustn't panic, so the walkers simply skip it.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::OnceLock;

use sha2::{Digest, Sha256};

use crate::diagnostics::{excerpt, Code, Diagnostic};
use crate::json::{Object, Value};
use crate::read::{parse_read, Read, Step};
use crate::runtime::{go_completion, is_go_identifier, Runtime, GO_COMPLETION_ATTRIBUTE};
use crate::schema::Path;

/// The largest definition, measured as compact JSON so whitespace and key order don't count.
pub const MAX_DEFINITION_BYTES: usize = 32 * 1024;

/// The longest description, in bytes of UTF-8. The schema can only bound characters.
pub const MAX_DESCRIPTION_BYTES: usize = 1024;

/// The most versions one observation can offer (SIL-056).
pub const MAX_VERSIONS: usize = 4;

/// The most observations in one document: the approved ceiling on a configuration (C-r49). A smaller
/// limit, such as dogfood's 10k, belongs to the control plane. This one bounds the index kept across
/// observations, to about 22 MiB at worst.
pub const MAX_OBSERVATIONS: usize = 100_000;

/// The most semantic problems reported for one document.
pub const MAX_SEMANTIC_DIAGNOSTICS: usize = 100;

/// The most values one definition reads from the running code, counted as distinct pairs of
/// execution point and read. Reading a start capture back with `start['name']`, and durations, aren't
/// reads of the code. One of A's agreed reader limits.
pub const MAX_READ_INPUTS: usize = 8;

/// The most comparisons, Boolean operators, presence tests and branch choices evaluated at one
/// execution point, on the costliest path through it. One of A's agreed reader limits.
pub const MAX_CONDITION_OPERATIONS: usize = 32;

/// The deepest a condition or a choice between reads can nest.
pub const MAX_EXPRESSION_DEPTH: usize = 16;

/// The most rules in one tracked operation.
pub const MAX_RULES: usize = 32;

/// The most outputs one trigger emits: its event, span, span update and each metric.
pub const MAX_OUTPUTS: usize = 8;

/// The most links one span or span update adds.
pub const MAX_LINKS: usize = 4;

/// The most warnings [`crate::compile_document`] hands over for one document, in all. Once they're
/// used up, later definitions carry none, so a document full of standard names can't make its
/// compiled form many times its own size. [`crate::compile_definition`] keeps each definition's own,
/// up to [`MAX_SEMANTIC_DIAGNOSTICS`].
pub const MAX_WARNINGS: usize = 1_000;

/// The most distinct metric names in one configuration. It bounds the index that finds metric
/// conflicts, as [`MAX_OBSERVATIONS`] bounds the others.
pub const MAX_METRIC_NAMES: usize = 100_000;

/// OpenTelemetry's semantic-convention namespaces, one per line after the comments. Compiled in from
/// `contracts/sil/schema`, so there's no second copy.
const STANDARD_NAMESPACES: &str =
    include_str!("../../../contracts/sil/schema/standard-namespaces.txt");

/// The OpenTelemetry namespace a name is in, if any: `http` for `http.route`.
fn standard_namespace(name: &str) -> Option<&'static str> {
    static NAMESPACES: OnceLock<HashSet<&'static str>> = OnceLock::new();
    let namespaces = NAMESPACES.get_or_init(|| {
        STANDARD_NAMESPACES
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .collect()
    });
    let (first, _) = name.split_once('.')?;
    namespaces.get(first).copied()
}

/// Warnings for one definition, with paths relative to it: each authored name written out in an
/// OpenTelemetry namespace. R36 lets authors use a standard name, but only with its standard meaning,
/// which a compiler can't check. At most [`MAX_SEMANTIC_DIAGNOSTICS`] of them.
pub(crate) fn standard_name_warnings(definition: &Value) -> Vec<Diagnostic> {
    let mut warnings = Problems::default();
    let Some(root) = object(definition) else {
        return warnings.list;
    };
    authored_emits(root, &Path::Root, &mut |emit, emit_path, _| {
        names_in_outputs(emit, emit_path, &mut warnings);
    });
    warnings.list
}

/// Visit each `emit` an author wrote, with its path: the definition's own and each rule's.
fn authored_emits<'a>(
    root: &'a Object,
    path: &Path,
    visit: &mut impl FnMut(Option<&'a Value>, &Path, Option<usize>),
) {
    visit(root.get("emit"), &Path::Key(path, "emit"), None);
    let rules_path = Path::Key(path, "on");
    for (position, rule) in items(root.get("on")).iter().enumerate() {
        let rule_path = Path::Index(&rules_path, position);
        let emit = object(rule).and_then(|rule| rule.get("emit"));
        visit(emit, &Path::Key(&rule_path, "emit"), Some(position));
    }
}

fn names_in_outputs(emit: Option<&Value>, path: &Path, warnings: &mut Problems) {
    let Some(emit) = emit.and_then(object) else {
        return;
    };
    for kind in ["event", "span", "span_update"] {
        let Some(output) = emit.get(kind).and_then(object) else {
            continue;
        };
        let output_path = Path::Key(path, kind);
        names_in_output(output, &output_path, warnings);
        let links_path = Path::Key(&output_path, "links");
        for (index, link) in items(output.get("links")).iter().enumerate() {
            if let Some(link) = object(link) {
                names_in_output(link, &Path::Index(&links_path, index), warnings);
            }
        }
    }
    let metrics_path = Path::Key(path, "metrics");
    for (index, metric) in items(emit.get("metrics")).iter().enumerate() {
        if let Some(metric) = object(metric) {
            names_in_output(metric, &Path::Index(&metrics_path, index), warnings);
        }
    }
}

/// An output's own name, when it's written out, and its attribute names.
fn names_in_output(output: &Object, path: &Path, warnings: &mut Problems) {
    if let Some(name) = output.get("name").and_then(text) {
        standard_name(name, &Path::Key(path, "name"), warnings);
    }
    let attributes = Path::Key(path, "attributes");
    for (key, _) in entries(output.get("attributes")) {
        standard_name(key, &Path::Key(&attributes, key), warnings);
    }
}

fn standard_name(name: &str, path: &Path, warnings: &mut Problems) {
    if let Some(namespace) = standard_namespace(name) {
        warnings.report(Code::StandardName, path, || {
            format!(
                "\"{}\" is in OpenTelemetry's {namespace} namespace, so use it only with its \
                 standard meaning",
                excerpt(name)
            )
        });
    }
}

/// Collects problems up to the cap.
#[derive(Default)]
pub(crate) struct Problems {
    pub(crate) list: Vec<Diagnostic>,
}

impl Problems {
    pub(crate) fn is_full(&self) -> bool {
        self.list.len() >= MAX_SEMANTIC_DIAGNOSTICS
    }

    fn report(&mut self, code: Code, path: &Path, message: impl FnOnce() -> String) {
        if !self.is_full() {
            self.list.push(Diagnostic {
                code,
                message: message(),
                path: Some(path.pointer()),
                position: None,
            });
        }
    }
}

fn object(value: &Value) -> Option<&Object> {
    match value {
        Value::Object(object) => Some(object),
        _ => None,
    }
}

fn text(value: &Value) -> Option<&str> {
    match value {
        Value::String(text) => Some(text),
        _ => None,
    }
}

fn items(value: Option<&Value>) -> &[Value] {
    match value {
        Some(Value::Array(items)) => items,
        _ => &[],
    }
}

fn entries(value: Option<&Value>) -> impl Iterator<Item = (&str, &Value)> {
    value.and_then(object).into_iter().flat_map(Object::iter)
}

/// What a phase can see and when it runs.
struct Phase<'a> {
    event: &'a str,
    has_operation: bool,
    local: Option<&'a Object>,
    /// The start captures, for a rule of a tracked operation.
    start: Option<&'a Object>,
    is_rule: bool,
}

impl Phase<'_> {
    /// A capture this phase can see.
    fn capture(&self, alias: &str) -> Option<&Object> {
        [self.local, self.start]
            .into_iter()
            .flatten()
            .find_map(|captures| captures.get(alias))
            .and_then(object)
    }

    /// The declared type of a capture this phase can see.
    fn declared_type(&self, alias: &str) -> Option<&str> {
        self.capture(alias)
            .and_then(|capture| capture.get("type"))
            .and_then(text)
    }
}

/// The checks for one definition. `path` points at the definition.
struct DefinitionCheck<'a, 'p> {
    problems: &'p mut Problems,
    runtime: Runtime,
    creates_span: bool,
    end_events: Vec<&'a str>,
}

/// Check one definition for `runtime` that matched the schema.
pub(crate) fn check_definition(
    definition: &Value,
    runtime: Runtime,
    path: &Path,
    problems: &mut Problems,
) {
    let Some(root) = object(definition) else {
        return;
    };
    let size = definition.to_json().len();
    if size > MAX_DEFINITION_BYTES {
        problems.report(Code::DefinitionTooLarge, path, || {
            format!("the definition is {size} bytes, over the limit of {MAX_DEFINITION_BYTES}")
        });
        return;
    }
    let creates_span = root
        .get("emit")
        .and_then(object)
        .is_some_and(|emit| emit.get("span").is_some());
    let end_events: Vec<&str> = items(
        root.get("end")
            .and_then(object)
            .and_then(|end| end.get("events")),
    )
    .iter()
    .filter_map(text)
    .collect();
    let before = problems.list.len();
    runtime_support(root, runtime, path, problems);
    let mut check = DefinitionCheck {
        problems,
        runtime,
        creates_span,
        end_events,
    };
    match root.get("start").and_then(object) {
        Some(start) => check.paired(root, start, path),
        None => {
            let capture = Path::Key(path, "capture");
            let when = Path::Key(path, "when");
            let emit = Path::Key(path, "emit");
            let phase = phase_of(root, None, false);
            check.phase(&phase, root, &capture, &when, root.get("emit"), &emit);
        }
    }
    // Counting the work in a definition that's already wrong would only add noise.
    if problems.list.len() == before {
        limits(root, path, problems);
    }
    own_metric_conflicts(root, path, problems);
}

/// The execution points Node captures: function boundaries only, with no interior points.
const NODE_POINTS: [&str; 3] = ["enter", "return", "unwind"];

/// Refuse what `runtime` can't do with this definition's target and points. A `locals` read on
/// Node is refused where reads are checked, in [`DefinitionCheck::path_read`].
fn runtime_support(root: &Object, runtime: Runtime, path: &Path, problems: &mut Problems) {
    let target = Path::Key(path, "target");
    let target_object = root.get("target").and_then(object);
    if runtime == Runtime::Rust {
        if !problems.is_full() {
            if let Err(problem) = crate::rust_profile::check_authored(root, path) {
                problems.list.push(problem);
            }
        }
        return;
    }
    if target_object.is_some_and(|target| target.get("cargo_target").is_some()) {
        problems.report(Code::UnsupportedOnRuntime, &target, || {
            "Only a Rust definition can name a Cargo target.".into()
        });
        return;
    }
    let module = target_object
        .and_then(|target| target.get("module"))
        .and_then(text);
    if let Some(module) = module {
        if !runtime.names_module(module) {
            problems.report(
                Code::UnsupportedOnRuntime,
                &Path::Key(&target, "module"),
                || {
                    format!(
                        "\"{}\" isn't a {} module: on {}, target.module is {}",
                        excerpt(module),
                        runtime.as_str(),
                        runtime.as_str(),
                        runtime.module_example()
                    )
                },
            );
        }
    }
    let proof = target_object.and_then(|target| target.get("source_proof"));
    if (runtime == Runtime::Ruby) != proof.is_some() {
        problems.report(
            Code::UnsupportedOnRuntime,
            &Path::Key(&target, "source_proof"),
            || {
                "Only a Ruby method target requires image, gem, file and prepared-site proof."
                    .into()
            },
        );
    }
    if runtime == Runtime::Ruby {
        ruby_support(root, path, problems);
        return;
    }
    if runtime == Runtime::Go {
        go_support(root, target_object, path, problems);
        return;
    }
    if runtime != Runtime::Node {
        return;
    }
    match root.get("start").and_then(object) {
        None => node_point(root, path, problems),
        Some(start) => {
            node_point(start, &Path::Key(path, "start"), problems);
            let rules = Path::Key(path, "on");
            for (index, rule) in items(root.get("on")).iter().enumerate() {
                if let Some(rule) = object(rule) {
                    node_point(rule, &Path::Index(&rules, index), problems);
                }
            }
        }
    }
    let end = Path::Key(path, "end");
    let ends_after = items(
        root.get("end")
            .and_then(object)
            .and_then(|end| end.get("events")),
    )
    .iter()
    .any(|event| text(event) == Some("after"));
    if ends_after {
        problems.report(
            Code::UnsupportedOnRuntime,
            &Path::Key(&end, "events"),
            || "on Node a tracked operation ends at return and unwind, never at after".to_owned(),
        );
    }
}

fn go_support(root: &Object, target: Option<&Object>, path: &Path, problems: &mut Problems) {
    let symbol = target
        .and_then(|target| target.get("symbol"))
        .and_then(text);
    if !symbol.is_some_and(|name| is_go_identifier(name) && name != "init") {
        let target = Path::Key(path, "target");
        problems.report(
            Code::UnsupportedOnRuntime,
            &Path::Key(&target, "symbol"),
            || {
                "Go targets name one package function, not init, a method, or a nested function."
                    .into()
            },
        );
    }
    if let Some(start) = root.get("start").and_then(object) {
        if !go_paired_span(root, start) {
            problems.report(Code::UnsupportedOnRuntime, path, || {
                "A paired Go Observation starts one span from a named scalar argument. It can add one scalar result to that same span at completion. A preview counts the same outputs instead.".into()
            });
        }
        return;
    }
    let phase = phase_of(root, None, false);
    let completion = go_completion(phase.event);
    if phase.event != "enter" && completion.is_none() {
        problems.report(Code::UnsupportedOnRuntime, &Path::Key(path, "at"), || {
            "Go Observations support entry, successful return, or designated error return.".into()
        });
        return;
    }
    let capture_path = Path::Key(path, "capture");
    if completion.is_some() && phase.local.map(Object::len) != Some(1) {
        problems.report(Code::UnsupportedOnRuntime, &capture_path, || {
            "A Go completion needs exactly one scalar result.".into()
        });
    }
    if let Some(captures) = phase.local {
        if completion.is_none() && captures.len() > 2 {
            problems.report(Code::UnsupportedOnRuntime, &capture_path, || {
                "A Go entry can capture at most two arguments.".into()
            });
        }
        for (alias, capture) in captures.iter().take(2) {
            if !go_scalar(capture, phase.event) {
                problems.report(
                    Code::UnsupportedOnRuntime,
                    &Path::Key(&capture_path, alias),
                    || {
                        if completion.is_some() {
                            "Read one Go int, float, bool or string from result or a literal result tuple index."
                        } else {
                            "Go can read only a named int, float, bool or string argument at entry."
                        }.into()
                    },
                );
            }
        }
    }
    if let Some(when) = root.get("when") {
        if !go_condition(when, &phase) {
            problems.report(Code::UnsupportedOnRuntime, &Path::Key(path, "when"), || {
                "Compare a Go capture to a literal of its exact type. Only numbers support ordering. String literals may use at most 4096 bytes.".into()
            });
        }
    }
    let valid_output = root.get("emit").and_then(object).is_some_and(|emit| {
        emit.len() == 1
            && (emit
                .get("event")
                .and_then(object)
                .is_some_and(|event| go_event(event, completion))
                || matches!(items(emit.get("metrics")), [metric] if go_metric(metric, &phase)))
    });
    if !valid_output {
        problems.report(Code::UnsupportedOnRuntime, &Path::Key(path, "emit"), || {
            if completion.is_some() {
                "A Go completion emits one captured event attribute with its completion label, one numeric metric with literal string labels, or a server-generated preview counter."
            } else {
                "Go supports one event with at most two captured attributes, or its server-generated preview counter."
            }.into()
        });
    }
}

fn go_scalar(capture: &Value, event: &str) -> bool {
    let Some(capture) = object(capture) else {
        return false;
    };
    if !matches!(
        capture.get("type").and_then(text),
        Some("int" | "float" | "bool" | "string")
    ) {
        return false;
    }
    let Some(read) = capture
        .get("read")
        .and_then(text)
        .and_then(|s| parse_read(s).ok())
    else {
        return false;
    };
    match (event, read.root, read.steps.as_slice()) {
        ("enter", "args", [Step::Key(name)]) => is_go_identifier(name),
        ("return" | "unwind", "result", []) => true,
        ("return" | "unwind", "result", [Step::Key(index)]) => {
            index.parse::<u32>().is_ok_and(|n| n.to_string() == *index)
        }
        _ => false,
    }
}

fn go_event(event: &Object, completion: Option<&str>) -> bool {
    let attributes = event.get("attributes").and_then(object);
    let Some(label) = completion else {
        return attributes.is_none_or(|attrs| {
            attrs.len() <= 2
                && attrs
                    .iter()
                    .all(|(_, value)| field_reference(value).is_some())
        });
    };
    let Some(attrs) = attributes else {
        return false;
    };
    let explicit = attrs.get(GO_COMPLETION_ATTRIBUTE);
    items(event.get("requires")).is_empty()
        && attrs.len() == 1 + usize::from(explicit.is_some())
        && explicit.is_none_or(|value| text(value) == Some(label))
        && attrs
            .iter()
            .any(|(_, value)| field_reference(value).is_some())
}

fn go_condition(when: &Value, phase: &Phase) -> bool {
    let Some((op, value)) = object(when).and_then(|node| node.iter().next()) else {
        return false;
    };
    let ordering = match op {
        "and" | "or" => {
            return items(Some(value))
                .iter()
                .all(|inner| go_condition(inner, phase))
        }
        "not" => return go_condition(value, phase),
        "gt" | "ge" | "lt" | "le" => true,
        "eq" | "ne" => false,
        _ => return false,
    };
    let [left, right] = items(Some(value)) else {
        return false;
    };
    let compatible = |field: &Value, literal: &Value| {
        let Some(kind) = field_reference(field).and_then(|alias| phase.declared_type(alias)) else {
            return false;
        };
        literal_fits(literal, kind)
            && (!ordering || matches!(kind, "int" | "float"))
            && !matches!(literal, Value::String(s) if s.len() > 4096)
    };
    compatible(left, right) || compatible(right, left)
}

fn go_metric(value: &Value, phase: &Phase) -> bool {
    if let Some((output, ..)) = go_preview(value) {
        return output == "/emit/event" || (phase.event != "enter" && output == "/emit/metrics/0");
    }
    if phase.event == "enter" {
        return false;
    }
    let Some(metric) = object(value) else {
        return false;
    };
    let kind = metric
        .get("value")
        .and_then(field_reference)
        .and_then(|alias| phase.declared_type(alias));
    matches!(kind, Some("int" | "float"))
        && matches!(
            metric.get("type").and_then(text),
            Some("counter" | "up_down_counter" | "gauge" | "histogram")
        )
        && metric
            .get("name")
            .and_then(text)
            .is_some_and(|name| !name.eq_ignore_ascii_case("observation_preview"))
        && metric.get("when").is_none()
        && entries(metric.get("attributes")).all(|(key, value)| {
            !key.to_ascii_lowercase().starts_with("observation_preview.") && text(value).is_some()
        })
}

fn go_preview(value: &Value) -> Option<(&str, &str, &str)> {
    let counter = object(value)?;
    let attrs = counter.get("attributes").and_then(object)?;
    let attr = |name| attrs.get(name).and_then(text);
    if counter.get("type").and_then(text) != Some("counter")
        || counter.get("name").and_then(text) != Some("observation_preview")
        || counter.get("unit").and_then(text) != Some("{match}")
        || counter.get("value") != Some(&Value::Int(1))
        || counter.get("when").is_some()
        || attrs.len() != 3
    {
        return None;
    }
    Some((
        attr("observation_preview.output")?,
        attr("observation_preview.id").filter(|s| !s.is_empty())?,
        attr("observation_preview.observation_id").filter(|s| !s.is_empty())?,
    ))
}

fn go_paired_capture(holder: &Object) -> Option<(&str, &str)> {
    let phase = phase_of(holder, None, false);
    let captures = phase.local?;
    if captures.len() != 1
        || holder
            .get("when")
            .is_some_and(|when| !go_condition(when, &phase))
    {
        return None;
    }
    let (alias, capture) = captures.iter().next()?;
    go_scalar(capture, phase.event).then_some((phase.event, alias))
}

fn go_paired_span(root: &Object, start: &Object) -> bool {
    let Some(("enter", argument)) = go_paired_capture(start) else {
        return false;
    };
    let Some(emit) = root.get("emit").and_then(object) else {
        return false;
    };
    if emit.len() != 1 {
        return false;
    }
    let preview = if let Some(span) = emit.get("span").and_then(object) {
        let valid = matches!(span.get("parent").and_then(text), Some("current" | "root"))
            && span.get("links").is_none()
            && span.get("attributes").and_then(object).is_none_or(|attrs| {
                attrs.len() <= 1
                    && attrs
                        .iter()
                        .all(|(_, value)| field_reference(value) == Some(argument))
            });
        if !valid {
            return false;
        }
        None
    } else {
        let [metric] = items(emit.get("metrics")) else {
            return false;
        };
        let Some(("/emit/span", id, observation)) = go_preview(metric) else {
            return false;
        };
        Some((id, observation))
    };
    match items(root.get("on")) {
        [] => true,
        [Value::Object(rule)] => go_paired_update(rule, preview),
        _ => false,
    }
}

fn go_paired_update(rule: &Object, preview: Option<(&str, &str)>) -> bool {
    let Some(("return" | "unwind", result)) = go_paired_capture(rule) else {
        return false;
    };
    let Some(emit) = rule.get("emit").and_then(object) else {
        return false;
    };
    if emit.len() != 1 {
        return false;
    }
    if let Some((id, observation)) = preview {
        return matches!(items(emit.get("metrics")), [metric]
            if go_preview(metric) == Some(("/on/0/emit/span_update", id, observation)));
    }
    emit.get("span_update")
        .and_then(object)
        .is_some_and(|update| {
            update.get("target").and_then(text) == Some("observation")
                && update.get("name").is_none()
                && update.get("status").is_none()
                && update.get("links").is_none()
                && update
                    .get("attributes")
                    .and_then(object)
                    .is_some_and(|attrs| {
                        attrs.len() == 1
                            && attrs
                                .iter()
                                .all(|(_, value)| field_reference(value) == Some(result))
                    })
        })
}

fn ruby_support(root: &Object, path: &Path, problems: &mut Problems) {
    let at = root
        .get("at")
        .and_then(object)
        .and_then(|at| at.get("event"))
        .and_then(text);
    let Some(point @ ("enter" | "return")) = at else {
        problems.report(Code::UnsupportedOnRuntime, &Path::Key(path, "at"), || {
            "Ruby Observations capture only method entry or a value produced by the method body."
                .into()
        });
        return;
    };
    if root.get("when").is_some() {
        problems.report(Code::UnsupportedOnRuntime, &Path::Key(path, "when"), || {
            "Ruby Observations do not evaluate conditions.".into()
        });
    }
    let event = root
        .get("emit")
        .and_then(object)
        .filter(|emit| emit.len() == 1)
        .and_then(|emit| emit.get("event"))
        .and_then(object);
    if !event.is_some_and(|event| {
        event.get("requires").is_none()
            && event
                .get("attributes")
                .and_then(object)
                .is_none_or(|attributes| {
                    attributes.iter().all(|(_, value)| {
                        object(value).is_some_and(|field| field.get("field").is_some())
                    })
                })
    }) {
        problems.report(Code::UnsupportedOnRuntime, &Path::Key(path, "emit"), || {
            "Ruby Observations emit one event with only optional captured fields.".into()
        });
    }
    if event
        .and_then(|event| event.get("name"))
        .and_then(text)
        .is_some_and(ruby_incomplete_event_name)
    {
        let emit = Path::Key(path, "emit");
        let event = Path::Key(&emit, "event");
        problems.report(
            Code::UnsupportedOnRuntime,
            &Path::Key(&event, "name"),
            || "Ruby Observations cannot report that a method did not finish.".into(),
        );
    }
    if let Some(captures) = root.get("capture").and_then(object) {
        let capture_path = Path::Key(path, "capture");
        for (alias, capture) in captures.iter() {
            let valid = object(capture).is_some_and(|capture| {
                let kind = capture.get("type").and_then(text);
                let Some(read) = capture
                    .get("read")
                    .and_then(text)
                    .and_then(|value| parse_read(value).ok())
                else {
                    return false;
                };
                match (point, read.root, read.steps.as_slice(), kind) {
                    ("enter", "args", [Step::Key(name), steps @ ..], kind) => {
                        name.as_bytes()
                            .first()
                            .is_some_and(|byte| byte.is_ascii_lowercase() || *byte == b'_')
                            && name
                                .bytes()
                                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
                            && ruby_value_capture(steps, kind)
                    }
                    ("return", "result", steps, kind) => ruby_value_capture(steps, kind),
                    _ => false,
                }
            });
            if !valid {
                problems.report(
                    Code::UnsupportedOnRuntime,
                    &Path::Key(&capture_path, alias),
                    || {
                        "Ruby reads only required arguments at entry or the value produced by the method body, directly or with .count as an int.".into()
                    },
                );
            }
        }
    }
}

fn ruby_value_capture(steps: &[Step<'_>], kind: Option<&str>) -> bool {
    matches!(
        (steps, kind),
        ([], Some("bool" | "int")) | ([Step::Stored("count")], Some("int"))
    )
}

fn ruby_incomplete_event_name(name: &str) -> bool {
    let mut previous = ("", "");
    name.split(|c: char| c.is_ascii_whitespace() || matches!(c, '.' | '_' | '-'))
        .filter(|word| !word.is_empty())
        .any(|word| {
            let (first, second) = previous;
            previous = (second, word);
            first.eq_ignore_ascii_case("did")
                && second.eq_ignore_ascii_case("not")
                && word.eq_ignore_ascii_case("finish")
        })
}

/// Refuse a point Node can't capture at `holder`'s `at`.
fn node_point(holder: &Object, path: &Path, problems: &mut Problems) {
    let event = holder
        .get("at")
        .and_then(object)
        .and_then(|at| at.get("event"))
        .and_then(text);
    if let Some(event) = event.filter(|event| !NODE_POINTS.contains(event)) {
        problems.report(Code::UnsupportedOnRuntime, &Path::Key(path, "at"), || {
            format!("Node captures only enter, return and unwind, so {event} isn't available")
        });
    }
}

/// One place a definition does work: a point definition's own point, a tracked operation's start,
/// or one of its rules.
struct Trigger<'a, 'p> {
    holder: &'a Object,
    path: &'p Path<'p>,
    emit: Option<&'a Value>,
    emit_path: &'p Path<'p>,
}

/// Check what one definition asks of the runtime against the per-definition limits.
fn limits(root: &Object, path: &Path, problems: &mut Problems) {
    let emit_path = Path::Key(path, "emit");
    let start_path = Path::Key(path, "start");
    let rules_path = Path::Key(path, "on");
    let rules = items(root.get("on"));
    if rules.len() > MAX_RULES {
        problems.report(Code::RuleLimit, &rules_path, || {
            format!("{} rules is over the limit of {MAX_RULES}", rules.len())
        });
        // Counting the rest would allocate for every rule, from a count the input chose.
        return;
    }
    let rule_paths: Vec<Path> = (0..rules.len())
        .map(|index| Path::Index(&rules_path, index))
        .collect();
    let rule_emit_paths: Vec<Path> = rule_paths
        .iter()
        .map(|rule| Path::Key(rule, "emit"))
        .collect();
    let mut triggers = Vec::with_capacity(rules.len() + 1);
    match root.get("start").and_then(object) {
        Some(start) => triggers.push(Trigger {
            holder: start,
            path: &start_path,
            emit: root.get("emit"),
            emit_path: &emit_path,
        }),
        None => triggers.push(Trigger {
            holder: root,
            path,
            emit: root.get("emit"),
            emit_path: &emit_path,
        }),
    }
    for (index, rule) in rules.iter().enumerate() {
        if let Some(rule) = object(rule) {
            triggers.push(Trigger {
                holder: rule,
                path: &rule_paths[index],
                emit: rule.get("emit"),
                emit_path: &rule_emit_paths[index],
            });
        }
    }

    // In an operation tracked from `before` an await, a rule at plain `after` runs at that same
    // await's `after`, so it's one execution point with a rule that names the operation.
    let tracked_after = root
        .get("start")
        .and_then(object)
        .and_then(|start| start.get("at"))
        .and_then(object)
        .filter(|at| at.get("event").and_then(text) == Some("before"))
        .and_then(|at| at.get("operation"))
        .map(|operation| {
            let mut point = Object::default();
            point.insert("event", Value::String("after".to_owned()));
            point.insert("operation", operation.clone());
            Value::Object(point).to_json()
        });
    let mut reads: BTreeSet<(String, String)> = BTreeSet::new();
    let mut operations: BTreeMap<String, usize> = BTreeMap::new();
    for trigger in &triggers {
        let at = trigger.holder.get("at").and_then(object);
        let plain_after =
            at.is_some_and(|at| at.len() == 1 && at.get("event").and_then(text) == Some("after"));
        let point = match (&tracked_after, plain_after) {
            (Some(tracked), true) => tracked.clone(),
            _ => trigger
                .holder
                .get("at")
                .map(Value::to_json)
                .unwrap_or_default(),
        };
        // Every expression this trigger evaluates: its condition, its captures and its metrics'
        // conditions. Each path is built where it's used, so nothing is allocated per item.
        let mut cost = 0usize;
        if let Some(when) = trigger.holder.get("when") {
            let when_path = Path::Key(trigger.path, "when");
            cost = cost.saturating_add(count_expression(
                when, &when_path, true, &point, &mut reads, problems,
            ));
        }
        let capture_path = Path::Key(trigger.path, "capture");
        for (alias, capture) in entries(trigger.holder.get("capture")) {
            if let Some(read) = object(capture).and_then(|capture| capture.get("read")) {
                let alias_path = Path::Key(&capture_path, alias);
                let read_path = Path::Key(&alias_path, "read");
                cost = cost.saturating_add(count_expression(
                    read, &read_path, false, &point, &mut reads, problems,
                ));
            }
        }
        let emit = trigger.emit.and_then(object);
        let metrics = items(emit.and_then(|emit| emit.get("metrics")));
        let metrics_path = Path::Key(trigger.emit_path, "metrics");
        for (index, metric) in metrics.iter().enumerate() {
            if let Some(when) = object(metric).and_then(|metric| metric.get("when")) {
                let metric_path = Path::Index(&metrics_path, index);
                let when_path = Path::Key(&metric_path, "when");
                cost = cost.saturating_add(count_expression(
                    when, &when_path, true, &point, &mut reads, problems,
                ));
            }
        }
        let total = operations.entry(point).or_insert(0);
        let was_within = *total <= MAX_CONDITION_OPERATIONS;
        *total = total.saturating_add(cost);
        if was_within && *total > MAX_CONDITION_OPERATIONS {
            let total = *total;
            problems.report(Code::ConditionOperationLimit, trigger.path, || {
                format!(
                    "the conditions at this execution point take up to {total} operations, over the \
                     limit of {MAX_CONDITION_OPERATIONS}"
                )
            });
        }

        if let Some(emit) = emit {
            let count = ["event", "span", "span_update"]
                .iter()
                .filter(|kind| emit.get(kind).is_some())
                .count()
                + metrics.len();
            if count > MAX_OUTPUTS {
                problems.report(Code::OutputLimit, trigger.emit_path, || {
                    format!("{count} outputs is over the limit of {MAX_OUTPUTS}")
                });
            }
            for kind in ["span", "span_update"] {
                let links = items(
                    emit.get(kind)
                        .and_then(object)
                        .and_then(|span| span.get("links")),
                );
                if links.len() > MAX_LINKS {
                    let kind_path = Path::Key(trigger.emit_path, kind);
                    problems.report(Code::LinkLimit, &Path::Key(&kind_path, "links"), || {
                        format!("{} links is over the limit of {MAX_LINKS}", links.len())
                    });
                }
            }
        }
    }
}

/// Check one condition or read against the depth limit, add its reads of the running code to
/// `reads`, and return what it costs on its costliest path.
fn count_expression(
    expression: &Value,
    path: &Path,
    is_condition: bool,
    point: &str,
    reads: &mut BTreeSet<(String, String)>,
    problems: &mut Problems,
) -> usize {
    let (depth, cost) = if is_condition {
        (condition_depth(expression), condition_cost(expression))
    } else {
        (read_depth(expression), read_cost(expression))
    };
    if depth > MAX_EXPRESSION_DEPTH {
        problems.report(Code::ExpressionDepthLimit, path, || {
            format!("this nests {depth} deep, over the limit of {MAX_EXPRESSION_DEPTH}")
        });
    }
    let mut visit = |source: &str, read_path: &Path| {
        let Ok(parsed) = parse_read(source) else {
            return;
        };
        if matches!(parsed.root, "start" | "duration_s" | "duration_ns") {
            return;
        }
        let key = (point.to_owned(), read_key(&parsed));
        if reads.len() <= MAX_READ_INPUTS && reads.insert(key) && reads.len() > MAX_READ_INPUTS {
            problems.report(Code::ReadInputLimit, read_path, || {
                format!(
                    "this is the definition's {}th distinct read of the running code, over the \
                     limit of {MAX_READ_INPUTS}",
                    MAX_READ_INPUTS + 1
                )
            });
        }
    };
    if is_condition {
        condition_reads(expression, path, &mut visit);
    } else {
        read_sources(expression, path, &mut visit);
    }
    cost
}

/// A read's identity when counting inputs, so `args['a']` and `args["a"]` are one read. Each step
/// is framed by its length, so no two reads share a key.
fn read_key(read: &Read) -> String {
    let mut key = read.root.to_owned();
    for step in &read.steps {
        let (kind, name) = match step {
            Step::Key(name) => ('[', name),
            Step::Stored(name) => ('.', name),
        };
        key.push(kind);
        key.push_str(&name.len().to_string());
        key.push(':');
        key.push_str(name);
    }
    key
}

/// How many operations a condition takes on its costliest path: each comparison, Boolean operator
/// and presence test counts one. `and` and `or` can evaluate every operand.
fn condition_cost(condition: &Value) -> usize {
    let Some(condition) = object(condition) else {
        return 0;
    };
    condition
        .iter()
        .map(|(operator, argument)| match operator {
            "not" => condition_cost(argument).saturating_add(1),
            "and" | "or" => items(Some(argument))
                .iter()
                .map(condition_cost)
                .fold(1usize, usize::saturating_add),
            _ => 1,
        })
        .fold(0, usize::saturating_add)
}

/// How many operations a read takes on its costliest path: a choice costs its condition, one to
/// choose, and the costlier branch.
fn read_cost(read: &Value) -> usize {
    let Some(choice) = object(read) else {
        return 0;
    };
    let Some(condition) = choice.get("if") else {
        return 0;
    };
    let branch = |key: &str| choice.get(key).map_or(0, read_cost);
    condition_cost(condition)
        .saturating_add(1)
        .saturating_add(branch("then").max(branch("else")))
}

/// How deep a condition nests. A comparison or presence test is one level.
fn condition_depth(condition: &Value) -> usize {
    let Some(condition) = object(condition) else {
        return 0;
    };
    condition
        .iter()
        .map(|(operator, argument)| match operator {
            "not" => condition_depth(argument) + 1,
            "and" | "or" => {
                items(Some(argument))
                    .iter()
                    .map(condition_depth)
                    .max()
                    .unwrap_or(0)
                    + 1
            }
            _ => 1,
        })
        .max()
        .unwrap_or(0)
}

/// How deep a read nests. A path or a literal is zero; a choice is one more than the deepest of its
/// condition and branches.
fn read_depth(read: &Value) -> usize {
    let Some(choice) = object(read) else {
        return 0;
    };
    let Some(condition) = choice.get("if") else {
        return 0;
    };
    let branch = |key: &str| choice.get(key).map_or(0, read_depth);
    condition_depth(condition)
        .max(branch("then"))
        .max(branch("else"))
        + 1
}

/// Visit each read string in a read, in every branch and in each choice's condition.
fn read_sources(read: &Value, path: &Path, visit: &mut dyn FnMut(&str, &Path)) {
    match read {
        Value::String(source) => visit(source, path),
        Value::Object(choice) => {
            if let Some(condition) = choice.get("if") {
                condition_reads(condition, &Path::Key(path, "if"), visit);
            }
            for branch in ["then", "else"] {
                if let Some(inner) = choice.get(branch) {
                    read_sources(inner, &Path::Key(path, branch), visit);
                }
            }
        }
        _ => {}
    }
}

/// Visit each read string a condition tests directly, through `present` or `is_null`.
fn condition_reads(condition: &Value, path: &Path, visit: &mut dyn FnMut(&str, &Path)) {
    let Some(condition) = object(condition) else {
        return;
    };
    for (operator, argument) in condition.iter() {
        let argument_path = Path::Key(path, operator);
        match operator {
            "and" | "or" => {
                for (index, inner) in items(Some(argument)).iter().enumerate() {
                    condition_reads(inner, &Path::Index(&argument_path, index), visit);
                }
            }
            "not" => condition_reads(argument, &argument_path, visit),
            "present" | "is_null" => {
                if let Some(source) = object(argument)
                    .and_then(|state| state.get("path"))
                    .and_then(text)
                {
                    visit(source, &Path::Key(&argument_path, "path"));
                }
            }
            _ => {}
        }
    }
}

fn phase_of<'a>(holder: &'a Object, start: Option<&'a Object>, is_rule: bool) -> Phase<'a> {
    let at = holder.get("at").and_then(object);
    Phase {
        event: at
            .and_then(|at| at.get("event"))
            .and_then(text)
            .unwrap_or(""),
        has_operation: at.is_some_and(|at| at.get("operation").is_some()),
        local: holder.get("capture").and_then(object),
        start,
        is_rule,
    }
}

impl DefinitionCheck<'_, '_> {
    fn paired(&mut self, root: &Object, start: &Object, path: &Path) {
        let start_path = Path::Key(path, "start");
        let phase = phase_of(start, None, false);
        let pairs_up = match phase.event {
            "enter" => self.end_events == ["return", "unwind"],
            "before" => self.end_events == ["after", "unwind"],
            _ => false,
        };
        if !pairs_up {
            let (event, events) = (phase.event, self.end_events.join(" and "));
            self.problems
                .report(Code::InvalidPairBoundaries, &Path::Key(path, "end"), || {
                    format!(
                        "an operation starting at {event} can't end at {events}: enter pairs with \
                     return and unwind, and before pairs with after and unwind"
                    )
                });
            // What the phases can read depends on the boundaries, so anything more would be noise.
            return;
        }
        let capture = Path::Key(&start_path, "capture");
        let when = Path::Key(&start_path, "when");
        let emit = Path::Key(path, "emit");
        self.phase(&phase, start, &capture, &when, root.get("emit"), &emit);

        let start_captures = start.get("capture").and_then(object);
        let rules_path = Path::Key(path, "on");
        for (index, rule) in items(root.get("on")).iter().enumerate() {
            let Some(rule) = object(rule) else { continue };
            let rule_path = Path::Index(&rules_path, index);
            let phase = phase_of(rule, start_captures, true);
            if phase.event == "after" && !phase.has_operation && !self.end_events.contains(&"after")
            {
                self.problems.report(Code::InvalidPairBoundaries, &Path::Key(&rule_path, "at"), || {
                    "this rule is at after with no operation, which only means something when the \
                     tracked operation starts at before"
                        .to_owned()
                });
                continue;
            }
            let capture = Path::Key(&rule_path, "capture");
            let when = Path::Key(&rule_path, "when");
            let emit = Path::Key(&rule_path, "emit");
            self.phase(&phase, rule, &capture, &when, rule.get("emit"), &emit);
        }
    }

    fn phase(
        &mut self,
        phase: &Phase,
        holder: &Object,
        capture_path: &Path,
        when_path: &Path,
        emit: Option<&Value>,
        emit_path: &Path,
    ) {
        if let Some(local) = phase.local {
            for (alias, capture) in local.iter() {
                let alias_path = Path::Key(capture_path, alias);
                if phase.start.is_some_and(|start| start.get(alias).is_some()) {
                    self.problems
                        .report(Code::CaptureShadowsStart, &alias_path, || {
                            format!("\"{}\" is already a start capture", excerpt(alias))
                        });
                }
                let Some(capture) = object(capture) else {
                    continue;
                };
                let declared = capture.get("type").and_then(text).unwrap_or("");
                if let Some(read) = capture.get("read") {
                    self.read(read, &Path::Key(&alias_path, "read"), declared, phase);
                }
            }
            self.cycles(local, capture_path);
        }
        if let Some(when) = holder.get("when") {
            self.condition(when, when_path, phase);
        }
        if let Some(emit) = emit.and_then(object) {
            self.outputs(emit, emit_path, phase);
        }
    }

    /// Check a capture's read: a path, a literal, or a choice between two reads.
    fn read(&mut self, read: &Value, path: &Path, declared: &str, phase: &Phase) {
        match read {
            Value::String(source) => {
                let Some(parsed) = self.path_read(source, path, phase) else {
                    return;
                };
                let required = match parsed.root {
                    "duration_s" => Some(("float", Code::DurationRequiresFloatSeconds)),
                    "duration_ns" => Some(("int", Code::DurationRequiresIntegerNanoseconds)),
                    _ => None,
                };
                if let Some((wanted, code)) = required {
                    if declared != wanted {
                        self.problems.report(code, path, || {
                            format!(
                                "{} must be captured as {wanted}, not {declared}",
                                parsed.root
                            )
                        });
                    }
                }
            }
            Value::Object(choice) => {
                if let Some(literal) = choice.get("literal") {
                    if !literal_fits(literal, declared) {
                        self.problems.report(Code::LiteralTypeMismatch, path, || {
                            format!("{} can't be a literal of type {declared}", literal.kind())
                        });
                    }
                    return;
                }
                if let Some(condition) = choice.get("if") {
                    self.condition(condition, &Path::Key(path, "if"), phase);
                }
                for branch in ["then", "else"] {
                    if let Some(read) = choice.get(branch) {
                        self.read(read, &Path::Key(path, branch), declared, phase);
                    }
                }
            }
            _ => {}
        }
    }

    /// Check a read string, and that its root is available in this phase.
    fn path_read<'t>(&mut self, source: &'t str, path: &Path, phase: &Phase) -> Option<Read<'t>> {
        let parsed = match parse_read(source) {
            Ok(parsed) => parsed,
            Err(problem) => {
                self.problems.report(problem.code, path, || problem.message);
                return None;
            }
        };
        match parsed.root {
            "locals" if self.runtime == Runtime::Node => {
                self.problems.report(Code::UnsupportedOnRuntime, path, || {
                    "Node can't read local variables: read args, result or exception instead"
                        .to_owned()
                });
            }
            "result"
                if phase.event != "return"
                    && !(self.runtime == Runtime::Go && phase.event == "unwind") =>
            {
                self.problems
                    .report(Code::ResultUnavailableInPhase, path, || {
                        format!("result only exists at return, not at {}", phase.event)
                    });
            }
            "exception" if !matches!(phase.event, "unwind" | "except") => {
                self.problems
                    .report(Code::ExceptionUnavailableInPhase, path, || {
                        format!(
                            "exception only exists at unwind or except, not at {}",
                            phase.event
                        )
                    });
            }
            "start" => {
                let name = match parsed.steps.first() {
                    Some(Step::Key(name)) => *name,
                    _ => "",
                };
                let known = phase.start.is_some_and(|start| start.get(name).is_some());
                if !known {
                    self.problems.report(Code::UnknownStartCapture, path, || {
                        format!(
                            "\"{}\" isn't a start capture this rule can see",
                            excerpt(name)
                        )
                    });
                }
            }
            "duration_s" | "duration_ns" => {
                let at_the_end = phase.is_rule
                    && self.end_events.contains(&phase.event)
                    && !(phase.event == "after" && phase.has_operation);
                if !at_the_end {
                    self.problems
                        .report(Code::DurationUnavailableInPhase, path, || {
                            "a duration is only known in a rule at the end of a tracked operation"
                                .to_owned()
                        });
                }
            }
            _ => {}
        }
        Some(parsed)
    }

    fn condition(&mut self, condition: &Value, path: &Path, phase: &Phase) {
        let Some(condition) = object(condition) else {
            return;
        };
        for (operator, argument) in condition.iter() {
            let argument_path = Path::Key(path, operator);
            match operator {
                "eq" | "ne" | "gt" | "ge" | "lt" | "le" => {
                    self.comparison(operator, argument, &argument_path, phase);
                }
                "and" | "or" => {
                    for (index, inner) in items(Some(argument)).iter().enumerate() {
                        self.condition(inner, &Path::Index(&argument_path, index), phase);
                    }
                }
                "not" => self.condition(argument, &argument_path, phase),
                "present" | "is_null" => {
                    let Some(state) = object(argument) else {
                        continue;
                    };
                    if let Some(source) = state.get("path").and_then(text) {
                        self.path_read(source, &Path::Key(&argument_path, "path"), phase);
                    } else {
                        self.operand(argument, &argument_path, phase);
                    }
                }
                _ => {}
            }
        }
    }

    fn comparison(&mut self, operator: &str, operands: &Value, path: &Path, phase: &Phase) {
        let operands = items(Some(operands));
        let mut kinds = Vec::with_capacity(2);
        for (index, operand) in operands.iter().enumerate() {
            self.operand(operand, &Path::Index(path, index), phase);
            kinds.push(comparison_kind(operand, phase));
        }
        let ordering = !matches!(operator, "eq" | "ne");
        let [Some(left), Some(right)] = kinds[..] else {
            // An unknown field is already reported, and there's nothing to compare it with.
            if ordering {
                for kind in kinds.iter().flatten() {
                    if *kind != "a number" {
                        self.problems.report(Code::ConditionTypeMismatch, path, || {
                            format!("{operator} only orders numbers, not {kind}")
                        });
                    }
                }
            }
            return;
        };
        if left != right {
            self.problems.report(Code::ConditionTypeMismatch, path, || {
                format!("{operator} can't compare {left} with {right}")
            });
        } else if ordering && left != "a number" {
            self.problems.report(Code::ConditionTypeMismatch, path, || {
                format!("{operator} only orders numbers, not {left}")
            });
        }
    }

    /// Check an operand: a `{"field": name}` reference is the only kind that can be wrong here.
    fn operand(&mut self, operand: &Value, path: &Path, phase: &Phase) {
        let Some(alias) = field_reference(operand) else {
            return;
        };
        if phase.declared_type(alias).is_none() {
            self.problems.report(Code::UnknownField, path, || {
                format!("\"{}\" isn't a capture this phase can see", excerpt(alias))
            });
        }
    }

    fn cycles(&mut self, local: &Object, path: &Path) {
        // Work out what each capture needs, then repeatedly settle any capture whose needs are all
        // settled. Whatever is left is in a cycle or depends on one.
        let mut needs: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
        for (alias, capture) in local.iter() {
            let mut found = BTreeSet::new();
            if let Some(read) = object(capture).and_then(|capture| capture.get("read")) {
                read_fields(read, &mut |field| {
                    if local.get(field).is_some() {
                        found.insert(field);
                    }
                });
            }
            needs.insert(alias, found);
        }
        loop {
            let settled: Vec<&str> = needs
                .iter()
                .filter(|(_, found)| found.is_empty())
                .map(|(alias, _)| *alias)
                .collect();
            if settled.is_empty() {
                break;
            }
            for alias in settled {
                needs.remove(alias);
                for found in needs.values_mut() {
                    found.remove(alias);
                }
            }
        }
        if let Some(alias) = needs.keys().next() {
            self.problems
                .report(Code::CaptureCycle, &Path::Key(path, alias), || {
                    format!(
                        "\"{}\" is part of or depends on a cycle of captures",
                        excerpt(alias)
                    )
                });
        }
    }

    fn outputs(&mut self, emit: &Object, path: &Path, phase: &Phase) {
        if let Some(event) = emit.get("event").and_then(object) {
            self.event(event, &Path::Key(path, "event"), phase);
        }
        if let Some(span) = emit.get("span").and_then(object) {
            self.span(span, &Path::Key(path, "span"), phase);
        }
        if let Some(update) = emit.get("span_update").and_then(object) {
            self.span_update(update, &Path::Key(path, "span_update"), phase);
        }
        let metrics = Path::Key(path, "metrics");
        for (index, metric) in items(emit.get("metrics")).iter().enumerate() {
            if let Some(metric) = object(metric) {
                self.metric(metric, &Path::Index(&metrics, index), phase);
            }
        }
    }

    fn event(&mut self, event: &Object, path: &Path, phase: &Phase) {
        self.name(event.get("name"), &Path::Key(path, "name"));
        self.attributes(event, path, phase);
        let requires = Path::Key(path, "requires");
        for (index, required) in items(event.get("requires")).iter().enumerate() {
            let Some(required) = text(required) else {
                continue;
            };
            let selected = entries(event.get("attributes"))
                .any(|(_, operand)| field_reference(operand) == Some(required));
            if !selected {
                self.problems.report(
                    Code::RequiresNotSelected,
                    &Path::Index(&requires, index),
                    || {
                        format!(
                            "\"{}\" isn't used by this event's attributes",
                            excerpt(required)
                        )
                    },
                );
            }
        }
    }

    fn span(&mut self, span: &Object, path: &Path, phase: &Phase) {
        self.name(span.get("name"), &Path::Key(path, "name"));
        self.attributes(span, path, phase);
        if let Some(parent) = span.get("parent").and_then(object) {
            if let Some(context) = parent.get("context").and_then(object) {
                let parent_path = Path::Key(path, "parent");
                self.span_context(context, &Path::Key(&parent_path, "context"), phase);
            }
        }
        self.links(span, path, phase);
    }

    fn span_update(&mut self, update: &Object, path: &Path, phase: &Phase) {
        if update.get("target").and_then(text) == Some("observation") && !self.creates_span {
            self.problems
                .report(Code::NoOwnedSpan, &Path::Key(path, "target"), || {
                    "this definition creates no span, so there's no observation span to update"
                        .to_owned()
                });
        }
        self.attributes(update, path, phase);
        if let Some(name) = update.get("name") {
            let name_path = Path::Key(path, "name");
            self.operand(name, &name_path, phase);
            self.name(Some(name), &name_path);
            let mut results_allow_a_name = true;
            if let Some(read) = field_reference(name)
                .and_then(|alias| phase.capture(alias))
                .and_then(|capture| capture.get("read"))
            {
                results_allow_a_name = false;
                read_results(read, phase.start, &mut |result| {
                    if let Some(result) = result {
                        self.reserved(result, &name_path);
                    }
                    results_allow_a_name |= result != Some("");
                });
            }
            let can_be_a_name = match field_reference(name) {
                Some(alias) => {
                    results_allow_a_name
                        && phase
                            .declared_type(alias)
                            .is_none_or(|kind| kind == "string")
                }
                None => matches!(name, Value::String(text) if !text.is_empty()),
            };
            if !can_be_a_name {
                self.problems
                    .report(Code::SpanNameRequiresString, &name_path, || {
                        "a span's new name must be a non-empty string, or a capture declared as \
                         string that isn't always empty"
                            .to_owned()
                    });
            }
        }
        if let Some(status) = update.get("status").and_then(object) {
            self.status(status, &Path::Key(path, "status"), phase);
        }
        self.links(update, path, phase);
    }

    fn status(&mut self, status: &Object, path: &Path, phase: &Phase) {
        let Some(description) = status.get("description") else {
            return;
        };
        let description_path = Path::Key(path, "description");
        self.operand(description, &description_path, phase);
        if status.get("code").and_then(text) != Some("error") {
            self.problems
                .report(Code::InvalidStatusDescription, &description_path, || {
                    "only a status with code error can have a description".to_owned()
                });
        }
        let is_string = match field_reference(description) {
            Some(alias) => phase
                .declared_type(alias)
                .is_none_or(|kind| kind == "string"),
            None => matches!(description, Value::String(_)),
        };
        if !is_string {
            self.problems
                .report(Code::InvalidStatusDescription, &description_path, || {
                    "a status description must be a string".to_owned()
                });
        }
    }

    fn links(&mut self, holder: &Object, path: &Path, phase: &Phase) {
        let links = Path::Key(path, "links");
        for (index, link) in items(holder.get("links")).iter().enumerate() {
            let Some(link) = object(link) else { continue };
            let link_path = Path::Index(&links, index);
            if let Some(context) = link.get("context").and_then(object) {
                self.span_context(context, &Path::Key(&link_path, "context"), phase);
            }
            self.attributes(link, &link_path, phase);
        }
    }

    fn span_context(&mut self, context: &Object, path: &Path, phase: &Phase) {
        for (key, operand) in context.iter() {
            self.operand(operand, &Path::Key(path, key), phase);
        }
    }

    fn metric(&mut self, metric: &Object, path: &Path, phase: &Phase) {
        self.name(metric.get("name"), &Path::Key(path, "name"));
        self.attributes(metric, path, phase);
        if let Some(when) = metric.get("when") {
            self.condition(when, &Path::Key(path, "when"), phase);
        }
        let Some(value) = metric.get("value") else {
            return;
        };
        let value_path = Path::Key(path, "value");
        self.operand(value, &value_path, phase);
        let instrument = metric.get("type").and_then(text).unwrap_or("");
        match value {
            Value::Int(_) | Value::Float(_) => {
                let negative = match value {
                    Value::Int(number) => *number < 0,
                    Value::Float(number) => *number < 0.0,
                    _ => false,
                };
                if negative && matches!(instrument, "counter" | "histogram") {
                    self.problems
                        .report(Code::NegativeMeasurement, &value_path, || {
                            format!("a {instrument} can't record a negative value")
                        });
                }
            }
            Value::String(_) | Value::Bool(_) => {
                self.problems
                    .report(Code::MetricRequiresNumber, &value_path, || {
                        format!("a metric's value can't be {}", value.kind())
                    });
            }
            _ => {
                let declared = field_reference(value).and_then(|alias| phase.declared_type(alias));
                if declared.is_some_and(|kind| !matches!(kind, "int" | "float")) {
                    self.problems
                        .report(Code::MetricRequiresNumber, &value_path, || {
                            "a metric's value must be a capture declared as int or float".to_owned()
                        });
                }
            }
        }
    }

    fn attributes(&mut self, holder: &Object, path: &Path, phase: &Phase) {
        let attributes = Path::Key(path, "attributes");
        for (key, operand) in entries(holder.get("attributes")) {
            let attribute = Path::Key(&attributes, key);
            self.reserved(key, &attribute);
            self.operand(operand, &attribute, phase);
        }
    }

    /// Check a name that's written out. A value read at runtime can't be known here.
    fn name(&mut self, name: Option<&Value>, path: &Path) {
        if let Some(name) = name.and_then(text) {
            self.reserved(name, path);
        }
    }

    fn reserved(&mut self, name: &str, path: &Path) {
        if name.starts_with("struct.") || name.starts_with("otel.") {
            self.problems.report(Code::ReservedName, path, || {
                format!(
                    "\"{}\" is reserved: authors can't use struct.* or otel.*",
                    excerpt(name)
                )
            });
        }
    }
}

/// Visit what a read can produce, in every branch and through a read of a start capture: a literal
/// string, or `None` for anything else, such as a value only known at runtime. `start` is `None` once
/// inside a start capture, so a capture reading itself can't loop.
fn read_results<'v>(
    read: &'v Value,
    start: Option<&'v Object>,
    visit: &mut dyn FnMut(Option<&'v str>),
) {
    match read {
        Value::String(source) => {
            let parsed = parse_read(source).ok();
            let inner = parsed.as_ref().and_then(|parsed| {
                let ("start", [Step::Key(alias)]) = (parsed.root, parsed.steps.as_slice()) else {
                    return None;
                };
                start?.get(alias).and_then(object)?.get("read")
            });
            match inner {
                Some(inner) => read_results(inner, None, visit),
                None => visit(None),
            }
        }
        Value::Object(read) => {
            if let Some(literal) = read.get("literal") {
                visit(text(literal));
            }
            for branch in ["then", "else"] {
                if let Some(inner) = read.get(branch) {
                    read_results(inner, start, visit);
                }
            }
        }
        _ => visit(None),
    }
}

fn field_reference(operand: &Value) -> Option<&str> {
    let operand = object(operand)?;
    if operand.len() != 1 {
        return None;
    }
    operand.get("field").and_then(text)
}

/// What a comparison sees an operand as. Integers and floats are both numbers here, unlike in a
/// literal read, because comparing them has an exact answer.
fn comparison_kind(operand: &Value, phase: &Phase) -> Option<&'static str> {
    match operand {
        Value::Bool(_) => Some("a boolean"),
        Value::Int(_) | Value::Float(_) => Some("a number"),
        Value::String(_) => Some("a string"),
        _ => match phase.declared_type(field_reference(operand)?)? {
            "bool" => Some("a boolean"),
            "int" | "float" => Some("a number"),
            "string" => Some("a string"),
            _ => None,
        },
    }
}

/// Call `found` with each capture a read's conditions refer to.
fn read_fields<'a>(read: &'a Value, found: &mut impl FnMut(&'a str)) {
    let Some(choice) = object(read) else {
        return;
    };
    if let Some(condition) = choice.get("if") {
        condition_fields(condition, found);
    }
    for branch in ["then", "else"] {
        if let Some(read) = choice.get(branch) {
            read_fields(read, found);
        }
    }
}

fn condition_fields<'a>(condition: &'a Value, found: &mut impl FnMut(&'a str)) {
    let Some(condition) = object(condition) else {
        return;
    };
    for (operator, argument) in condition.iter() {
        match operator {
            "eq" | "ne" | "gt" | "ge" | "lt" | "le" => {
                for operand in items(Some(argument)) {
                    if let Some(alias) = field_reference(operand) {
                        found(alias);
                    }
                }
            }
            "and" | "or" => {
                for inner in items(Some(argument)) {
                    condition_fields(inner, found);
                }
            }
            "not" => condition_fields(argument, found),
            "present" | "is_null" => {
                if let Some(alias) = field_reference(argument) {
                    found(alias);
                }
            }
            _ => {}
        }
    }
}

/// A literal read must match its declared type exactly: `1.0` doesn't fit `int`, and `1` doesn't
/// fit `float`.
fn literal_fits(literal: &Value, declared: &str) -> bool {
    matches!(
        (literal, declared),
        (Value::Bool(_), "bool")
            | (Value::Int(_), "int")
            | (Value::Float(_), "float")
            | (Value::String(_), "string")
    )
}

/// Whether `text` is a real UTC moment, written `YYYY-MM-DDTHH:MM:SS` with an optional fraction of
/// up to nine digits and a final `Z`. The schema only checks the `Z`.
pub(crate) fn is_retirement_timestamp(text: &str) -> bool {
    let Some(text) = text.strip_suffix('Z') else {
        return false;
    };
    let (whole, fraction) = match text.split_once('.') {
        Some((whole, fraction)) => (whole, Some(fraction)),
        None => (text, None),
    };
    if let Some(fraction) = fraction {
        let digits = fraction.bytes().all(|byte| byte.is_ascii_digit());
        if !digits || fraction.is_empty() || fraction.len() > 9 {
            return false;
        }
    }
    let bytes = whole.as_bytes();
    if bytes.len() != 19
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || bytes[10] != b'T'
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return false;
    }
    let number = |from: usize, to: usize| -> Option<u32> {
        let slice = bytes.get(from..to)?;
        if !slice.iter().all(u8::is_ascii_digit) {
            return None;
        }
        slice.iter().try_fold(0u32, |total, byte| {
            Some(total * 10 + u32::from(byte - b'0'))
        })
    };
    let (Some(year), Some(month), Some(day), Some(hour), Some(minute), Some(second)) = (
        number(0, 4),
        number(5, 7),
        number(8, 10),
        number(11, 13),
        number(14, 16),
        number(17, 19),
    ) else {
        return false;
    };
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let days = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return false,
    };
    year >= 1 && (1..=days).contains(&day) && hour < 24 && minute < 60 && second < 60
}

/// A fixed-size stand-in for a string, so an index doesn't hold the strings themselves.
fn fingerprint(parts: &[&str]) -> [u8; 16] {
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update((part.len() as u64).to_be_bytes());
        hasher.update(part.as_bytes());
    }
    let digest = hasher.finalize();
    let mut short = [0; 16];
    short.copy_from_slice(&digest[..16]);
    short
}

/// What the checks across observations remember about the observations already read. It holds 16
/// bytes and an index per observation and per span target, not the observations.
#[derive(Default)]
pub(crate) struct DocumentIndex {
    ids: HashMap<[u8; 16], usize>,
    span_targets: HashMap<[u8; 16], usize>,
    metrics: HashMap<[u8; 16], MetricEntry>,
    /// Whether [`MAX_METRIC_NAMES`] was reached, so later names go unchecked.
    metrics_full: bool,
}

/// What the index remembers about the first metric with a name.
struct MetricEntry {
    unit: [u8; 16],
    /// Below [`MAX_OBSERVATIONS`], so it fits.
    observation: u32,
    /// Into [`METRIC_KINDS`].
    kind: u8,
}

/// The metric instruments, as written in SIL.
const METRIC_KINDS: [&str; 4] = ["counter", "up_down_counter", "histogram", "gauge"];

/// Reusable conflict inputs: full strings are fingerprinted before their bounded diagnostic
/// excerpts are retained. Event-only definitions retain neither their target nor event names.
#[derive(Debug, Clone, Default)]
pub(crate) struct ConflictSignatures {
    span: Option<SpanSignature>,
    metrics: Box<[(MetricSignature, MetricLocation)]>,
}

#[derive(Debug, Clone)]
struct SpanSignature {
    target: [u8; 16],
    module: String,
    symbol: String,
}

impl SpanSignature {
    fn of(definition: &Value) -> Option<Self> {
        let definition = object(definition)?;
        definition.get("emit").and_then(object)?.get("span")?;
        let target = definition.get("target").and_then(object)?;
        let part = |key| target.get(key).and_then(text).unwrap_or("");
        let (module, symbol) = (part("module"), part("symbol"));
        Some(Self {
            target: fingerprint(&[module, symbol]),
            module: excerpt(module),
            symbol: excerpt(symbol),
        })
    }
}

#[derive(Debug, Clone)]
struct MetricSignature {
    name_key: [u8; 16],
    unit_key: [u8; 16],
    kind: u8,
    name: String,
    unit: String,
}

impl MetricSignature {
    fn of(metric: &Object) -> Option<Self> {
        let (name, kind, unit) = metric_shape(metric)?;
        Some(Self {
            name_key: fingerprint(&[name]),
            unit_key: fingerprint(&[unit]),
            kind,
            name: excerpt(name),
            unit: excerpt(unit),
        })
    }
}

#[derive(Debug, Clone, Copy)]
struct MetricLocation {
    rule: Option<usize>,
    position: usize,
}

impl ConflictSignatures {
    pub(crate) fn of(definition: &Value) -> Self {
        let mut metrics = Vec::new();
        if let Some(root) = object(definition) {
            // Deduplicate by the full name, just as the streaming document check does.
            let mut seen: HashSet<&str> = HashSet::new();
            metrics_of(root, &Path::Root, &mut |metric, _, location| {
                let name = metric.get("name").and_then(text).unwrap_or("");
                if seen.insert(name) {
                    if let Some(signature) = MetricSignature::of(metric) {
                        metrics.push((signature, location));
                    }
                }
            });
        }
        Self {
            span: SpanSignature::of(definition),
            metrics: metrics.into_boxed_slice(),
        }
    }
}

impl DocumentIndex {
    /// Check one observation for `runtime` that matched the schema, on its own and against those
    /// before it.
    pub(crate) fn check_observation(
        &mut self,
        index: usize,
        observation: &Value,
        runtime: Runtime,
        problems: &mut Problems,
    ) {
        let Some(item) = object(observation) else {
            return;
        };
        let observations = Path::Key(&Path::Root, "observations");
        let path = Path::Index(&observations, index);
        if index >= MAX_OBSERVATIONS {
            if index == MAX_OBSERVATIONS {
                problems.report(Code::TooManyObservations, &path, || {
                    format!("a document can have at most {MAX_OBSERVATIONS} observations")
                });
            }
            return;
        }
        let id = item.get("id").and_then(text).unwrap_or("");
        if let Some(first) = self.ids.get(&fingerprint(&[id])) {
            problems.report(
                Code::DuplicateObservationId,
                &Path::Key(&path, "id"),
                || format!("\"{}\" is also the id of observation {first}", excerpt(id)),
            );
        } else {
            self.ids.insert(fingerprint(&[id]), index);
        }
        description(item, &path, problems);

        let versions = items(item.get("versions"));
        let versions_path = Path::Key(&path, "versions");
        if versions.len() > MAX_VERSIONS {
            problems.report(Code::CandidateLimit, &versions_path, || {
                format!(
                    "{} versions is over the limit of {MAX_VERSIONS}",
                    versions.len()
                )
            });
        }
        let enabled = !matches!(item.get("enabled"), Some(Value::Bool(false)));
        for (position, version) in versions.iter().enumerate() {
            let Some(version) = object(version) else {
                continue;
            };
            let version_path = Path::Index(&versions_path, position);
            description(version, &version_path, problems);
            if let Some(moment) = version.get("retire_at").and_then(text) {
                if !is_retirement_timestamp(moment) {
                    problems.report(
                        Code::InvalidRetirementTimestamp,
                        &Path::Key(&version_path, "retire_at"),
                        || format!("\"{}\" isn't a real UTC date and time", excerpt(moment)),
                    );
                }
            }
            if let Some(definition) = version.get("definition") {
                let definition_path = Path::Key(&version_path, "definition");
                check_definition(definition, runtime, &definition_path, problems);
                // A version past the limit is already refused, and indexing it would let a refused
                // document take more memory than any accepted one.
                if enabled && position < MAX_VERSIONS {
                    self.span_conflict(index, id, definition, &definition_path, problems);
                    self.metric_conflicts(index, definition, &definition_path, problems);
                }
            }
        }
    }

    /// A span creator conflicts with one on the same target in another observation. Versions of one
    /// observation don't conflict, because a process installs only one of them. Comparing every
    /// version across observations can refuse a pair that wouldn't run together, as
    /// `check_contracts.py` does: only the SDK knows which versions bind.
    pub(crate) fn span_conflict(
        &mut self,
        index: usize,
        id: &str,
        definition: &Value,
        path: &Path,
        problems: &mut Problems,
    ) {
        let Some(signature) = SpanSignature::of(definition) else {
            return;
        };
        self.index_span(index, id, &signature, path, problems);
    }

    fn index_span(
        &mut self,
        index: usize,
        id: &str,
        signature: &SpanSignature,
        path: &Path,
        problems: &mut Problems,
    ) {
        let owner = *self.span_targets.entry(signature.target).or_insert(index);
        if owner != index {
            problems.report(Code::SpanConflict, &Path::Key(path, "target"), || {
                format!(
                    "\"{}\" and observation {owner} both create a span on {}.{}. Keep one span \
                     creator and combine its annotations",
                    excerpt(id),
                    signature.module,
                    signature.symbol
                )
            });
        }
    }
}

impl DocumentIndex {
    /// Metrics with one name must agree on their instrument and unit, everywhere a configuration
    /// could record them: across observations and across versions of one observation. A process
    /// records each version it installs into the same instrument, and so does every process of the
    /// service. Integer and float values can share an instrument. Within one definition,
    /// [`check_definition`] already compares them, so only a name's first metric in each definition
    /// is compared here.
    pub(crate) fn metric_conflicts(
        &mut self,
        index: usize,
        definition: &Value,
        path: &Path,
        problems: &mut Problems,
    ) {
        let (Some(root), Ok(observation)) = (object(definition), u32::try_from(index)) else {
            return;
        };
        let mut seen: HashSet<&str> = HashSet::new();
        metrics_of(root, path, &mut |metric, metric_path, _| {
            let name = metric.get("name").and_then(text).unwrap_or("");
            if seen.insert(name) {
                self.index_metric(observation, metric, metric_path, problems);
            }
        });
    }

    fn index_metric(
        &mut self,
        observation: u32,
        metric: &Object,
        metric_path: &Path,
        problems: &mut Problems,
    ) {
        let Some(signature) = MetricSignature::of(metric) else {
            return;
        };
        self.index_metric_signature(observation, &signature, metric_path, problems);
    }

    fn index_metric_signature(
        &mut self,
        observation: u32,
        signature: &MetricSignature,
        metric_path: &Path,
        problems: &mut Problems,
    ) {
        let Some(first) = self.metrics.get(&signature.name_key) else {
            if self.metrics.len() < MAX_METRIC_NAMES {
                self.metrics.insert(
                    signature.name_key,
                    MetricEntry {
                        unit: signature.unit_key,
                        observation,
                        kind: signature.kind,
                    },
                );
            } else if !self.metrics_full {
                self.metrics_full = true;
                problems.report(
                    Code::TooManyMetricNames,
                    &Path::Key(metric_path, "name"),
                    || format!("a configuration can have at most {MAX_METRIC_NAMES} metric names"),
                );
            }
            return;
        };
        let elsewhere = if first.observation == observation {
            "in another version of this observation".to_owned()
        } else {
            format!("in observation {}", first.observation)
        };
        metric_conflict(
            (&signature.name, signature.kind, &signature.unit),
            (first.kind, first.unit == signature.unit_key),
            &elsewhere,
            metric_path,
            problems,
        );
    }

    /// The publication path uses exactly the same index operations and fingerprints as the
    /// streaming document path, without retaining or hashing full strings under the DB locks.
    pub(crate) fn check_signatures(
        &mut self,
        index: usize,
        id: &str,
        signatures: &ConflictSignatures,
        path: &Path,
        problems: &mut Problems,
    ) {
        if let Some(span) = &signatures.span {
            self.index_span(index, id, span, path, problems);
        }
        let Ok(observation) = u32::try_from(index) else {
            return;
        };
        for (metric, location) in &signatures.metrics {
            let rules = Path::Key(path, "on");
            let rule = Path::Index(&rules, location.rule.unwrap_or(0));
            let holder = if location.rule.is_some() { &rule } else { path };
            let emit = Path::Key(holder, "emit");
            let metrics = Path::Key(&emit, "metrics");
            let metric_path = Path::Index(&metrics, location.position);
            self.index_metric_signature(observation, metric, &metric_path, problems);
        }
    }
}

/// The metric instrument a kind index stands for.
fn metric_kind(kind: u8) -> &'static str {
    METRIC_KINDS.get(usize::from(kind)).copied().unwrap_or("")
}

/// A metric's name, instrument (as an index into [`METRIC_KINDS`]) and unit.
fn metric_shape(metric: &Object) -> Option<(&str, u8, &str)> {
    let field = |key: &str| metric.get(key).and_then(text).unwrap_or("");
    let kind = METRIC_KINDS
        .iter()
        .position(|kind| *kind == field("type"))?;
    Some((field("name"), u8::try_from(kind).ok()?, field("unit")))
}

/// Report a metric that differs from the first with its name: the instrument if that differs, or
/// else the unit.
fn metric_conflict(
    (name, kind, unit): (&str, u8, &str),
    (first_kind, same_unit): (u8, bool),
    elsewhere: &str,
    path: &Path,
    problems: &mut Problems,
) {
    if first_kind != kind {
        let (kind, first_kind) = (metric_kind(kind), metric_kind(first_kind));
        problems.report(Code::MetricConflict, &Path::Key(path, "type"), || {
            format!(
                "\"{}\" is a {kind} here but a {first_kind} {elsewhere}. Give a different \
                 instrument a different name",
                excerpt(name)
            )
        });
    } else if !same_unit {
        problems.report(Code::MetricConflict, &Path::Key(path, "unit"), || {
            format!(
                "\"{}\" has unit \"{}\" here but a different unit {elsewhere}. Give a different \
                 unit a different name",
                excerpt(name),
                excerpt(unit)
            )
        });
    }
}

/// Visit each metric in a definition, with its path: in its own outputs and in each rule's.
fn metrics_of<'a>(
    root: &'a Object,
    path: &Path,
    visit: &mut dyn FnMut(&'a Object, &Path, MetricLocation),
) {
    authored_emits(root, path, &mut |emit, emit_path, rule| {
        let metrics_path = Path::Key(emit_path, "metrics");
        let metrics = items(emit.and_then(object).and_then(|emit| emit.get("metrics")));
        for (position, metric) in metrics.iter().enumerate() {
            if let Some(metric) = object(metric) {
                visit(
                    metric,
                    &Path::Index(&metrics_path, position),
                    MetricLocation { rule, position },
                );
            }
        }
    });
}

/// Metrics with one name in one definition must agree on their instrument and unit. This holds even
/// for a stopped observation, and for a definition compiled on its own.
fn own_metric_conflicts(root: &Object, path: &Path, problems: &mut Problems) {
    let mut first: BTreeMap<&str, (u8, &str)> = BTreeMap::new();
    metrics_of(root, path, &mut |metric, metric_path, _| {
        let Some((name, kind, unit)) = metric_shape(metric) else {
            return;
        };
        let (first_kind, first_unit) = *first.entry(name).or_insert((kind, unit));
        metric_conflict(
            (name, kind, unit),
            (first_kind, first_unit == unit),
            "elsewhere in this definition",
            metric_path,
            problems,
        );
    });
}

fn description(holder: &Object, path: &Path, problems: &mut Problems) {
    if let Some(description) = holder.get("description").and_then(text) {
        if description.len() > MAX_DESCRIPTION_BYTES {
            let size = description.len();
            problems.report(
                Code::DescriptionTooLong,
                &Path::Key(path, "description"),
                || format!("{size} bytes of UTF-8 is over the limit of {MAX_DESCRIPTION_BYTES}"),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json::parse;

    fn definition(text: &str) -> Value {
        parse(text.as_bytes()).expect(text)
    }

    fn codes(text: &str) -> Vec<Code> {
        let mut problems = Problems::default();
        check_definition(
            &definition(text),
            Runtime::Python,
            &Path::Root,
            &mut problems,
        );
        problems.list.iter().map(|problem| problem.code).collect()
    }

    /// A point definition at `event` capturing one value and exporting it on an event.
    fn point(event: &str, read: &str, kind: &str) -> String {
        format!(
            r#"{{"target":{{"module":"m","symbol":"f"}},"at":{{"event":"{event}"}},
            "capture":{{"x":{{"read":{read},"type":"{kind}"}}}},
            "emit":{{"event":{{"name":"e","attributes":{{"a":{{"field":"x"}}}}}}}}}}"#
        )
    }

    /// A function span with a start capture, and one rule at `event`.
    fn paired(event: &str, rule: &str) -> String {
        format!(
            r#"{{"target":{{"module":"m","symbol":"f"}},
            "start":{{"at":{{"event":"enter"}},"capture":{{"s":{{"read":"args['s']","type":"int"}}}}}},
            "end":{{"events":["return","unwind"]}},
            "emit":{{"span":{{"name":"n","kind":"internal","parent":"current"}}}},
            "on":[{{"at":{{"event":"{event}"}},{rule}}}]}}"#
        )
    }

    const EMPTY_EVENT: &str = r#""emit":{"event":{"name":"e"}}"#;

    #[test]
    fn each_root_is_available_only_where_it_exists() {
        let string = "string";
        for (event, read, code) in [
            ("enter", "\"result\"", Some(Code::ResultUnavailableInPhase)),
            (
                "unwind",
                "\"result['a']\"",
                Some(Code::ResultUnavailableInPhase),
            ),
            ("return", "\"result['a']\"", None),
            (
                "enter",
                "\"exception.type\"",
                Some(Code::ExceptionUnavailableInPhase),
            ),
            (
                "return",
                "\"exception.type\"",
                Some(Code::ExceptionUnavailableInPhase),
            ),
            ("unwind", "\"exception.type\"", None),
            ("enter", "\"start['s']\"", Some(Code::UnknownStartCapture)),
            ("enter", "\"args['a']\"", None),
            ("enter", "\"locals['a']\"", None),
        ] {
            let found = codes(&point(event, read, string));
            assert_eq!(
                found,
                code.into_iter().collect::<Vec<_>>(),
                "{event} {read}"
            );
        }
    }

    #[test]
    fn checks_paths_inside_conditions_too() {
        let read = r#"{"if":{"present":{"path":"result['a']"}},"then":{"literal":"x"},"else":{"literal":"y"}}"#;
        assert_eq!(
            codes(&point("enter", read, "string")),
            [Code::ResultUnavailableInPhase]
        );
        assert!(codes(&point("return", read, "string")).is_empty());
        let null_check = r#"{"if":{"not":{"is_null":{"path":"exception.message"}}},"then":{"literal":"x"},"else":{"literal":"y"}}"#;
        assert_eq!(
            codes(&point("enter", null_check, "string")),
            [Code::ExceptionUnavailableInPhase]
        );
    }

    #[test]
    fn checks_every_branch_of_a_conditional_read() {
        let read = r#"{"if":{"present":{"path":"args['a']"}},"then":{"literal":1},"else":{"if":{"present":{"path":"args['b']"}},"then":"len(x)","else":{"literal":1.0}}}"#;
        assert_eq!(
            codes(&point("enter", read, "int")),
            [Code::UnsupportedRead, Code::LiteralTypeMismatch]
        );
    }

    #[test]
    fn durations_exist_only_in_rules_at_the_end() {
        let rule = |read: &str, kind: &str| {
            format!(r#""capture":{{"d":{{"read":"{read}","type":"{kind}"}}}},{EMPTY_EVENT}"#)
        };
        assert!(codes(&paired("return", &rule("duration_s", "float"))).is_empty());
        assert!(codes(&paired("unwind", &rule("duration_ns", "int"))).is_empty());
        assert_eq!(
            codes(&paired("return", &rule("duration_s", "int"))),
            [Code::DurationRequiresFloatSeconds]
        );
        assert_eq!(
            codes(&paired("return", &rule("duration_ns", "float"))),
            [Code::DurationRequiresIntegerNanoseconds]
        );
        let at_a_handler = r#"{"event":"except","handler":{"source":"E"}}"#;
        let mut interior = paired("X", &rule("duration_s", "float"));
        interior = interior.replace(r#"{"event":"X"}"#, at_a_handler);
        assert_eq!(codes(&interior), [Code::DurationUnavailableInPhase]);
        assert_eq!(
            codes(&point("return", "\"duration_s\"", "float")),
            [Code::DurationUnavailableInPhase]
        );
    }

    #[test]
    fn a_duration_isnt_available_at_an_interior_after() {
        let text = r#"{"target":{"module":"m","symbol":"f"},
            "start":{"at":{"event":"before","operation":{"kind":"await_assignment","call":"a.b","assign_to":"c"}}},
            "end":{"events":["after","unwind"]},
            "on":[{"at":{"event":"after","operation":{"kind":"await_assignment","call":"a.b","assign_to":"c"}},
                   "capture":{"d":{"read":"duration_s","type":"float"}},"emit":{"event":{"name":"e"}}},
                  {"at":{"event":"after"},
                   "capture":{"d":{"read":"duration_s","type":"float"}},"emit":{"event":{"name":"e"}}}]}"#;
        assert_eq!(codes(text), [Code::DurationUnavailableInPhase]);
    }

    /// Accepted on purpose: a rule doesn't have to run inside the operation.
    #[test]
    fn a_rule_can_run_outside_its_tracked_operation() {
        let text = r#"{"target":{"module":"m","symbol":"f"},
            "start":{"at":{"event":"before","operation":{"kind":"await_assignment","call":"a.b","assign_to":"c"}}},
            "end":{"events":["after","unwind"]},
            "on":[{"at":{"event":"return"},
                   "capture":{"r":{"read":"result","type":"int"}},"emit":{"event":{"name":"e"}}}]}"#;
        assert!(codes(text).is_empty());
    }

    #[test]
    fn a_bare_after_needs_an_operation_to_be_after() {
        assert_eq!(
            codes(&paired("after", EMPTY_EVENT)),
            [Code::InvalidPairBoundaries]
        );
        // It's reported as itself, not as whatever else that makes wrong.
        let duration =
            format!(r#""capture":{{"d":{{"read":"duration_s","type":"float"}}}},{EMPTY_EVENT}"#);
        assert_eq!(
            codes(&paired("after", &duration)),
            [Code::InvalidPairBoundaries]
        );
    }

    #[test]
    fn starts_and_ends_must_pair_up() {
        let pair = |start: &str, end: &str| {
            format!(
                r#"{{"target":{{"module":"m","symbol":"f"}},"start":{{"at":{start}}},
                "end":{{"events":{end}}},"emit":{{"event":{{"name":"e"}}}}}}"#
            )
        };
        let enter = r#"{"event":"enter"}"#;
        let before = r#"{"event":"before","operation":{"kind":"await_assignment","call":"a.b","assign_to":"c"}}"#;
        let (function, region) = (r#"["return","unwind"]"#, r#"["after","unwind"]"#);
        assert!(codes(&pair(enter, function)).is_empty());
        assert!(codes(&pair(before, region)).is_empty());
        assert_eq!(codes(&pair(enter, region)), [Code::InvalidPairBoundaries]);
        assert_eq!(
            codes(&pair(before, function)),
            [Code::InvalidPairBoundaries]
        );
        for start in [r#"{"event":"return"}"#, r#"{"event":"unwind"}"#] {
            assert_eq!(codes(&pair(start, function)), [Code::InvalidPairBoundaries]);
        }
    }

    #[test]
    fn rules_see_their_own_captures_and_the_start_captures_only() {
        let uses = |alias: &str| {
            format!(
                r#""capture":{{"own":{{"read":"result","type":"int"}}}},
                "emit":{{"event":{{"name":"e","attributes":{{"a":{{"field":"{alias}"}}}}}}}}"#
            )
        };
        assert!(codes(&paired("return", &uses("own"))).is_empty());
        assert!(codes(&paired("return", &uses("s"))).is_empty());
        assert_eq!(
            codes(&paired("return", &uses("other"))),
            [Code::UnknownField]
        );
        // The start's own outputs can't see a rule's capture.
        let text = paired("return", &uses("own")).replace(
            r#""emit":{"span":{"name":"n","kind":"internal","parent":"current"}}"#,
            r#""emit":{"span":{"name":"n","kind":"internal","parent":"current","attributes":{"a":{"field":"own"}}}}"#,
        );
        assert_eq!(codes(&text), [Code::UnknownField]);
    }

    #[test]
    fn a_rule_cant_reuse_a_start_captures_name() {
        let rule = format!(r#""capture":{{"s":{{"read":"result","type":"int"}}}},{EMPTY_EVENT}"#);
        assert_eq!(codes(&paired("return", &rule)), [Code::CaptureShadowsStart]);
    }

    #[test]
    fn start_reads_need_a_start_capture_by_that_name() {
        let rule = |name: &str| {
            format!(r#""capture":{{"c":{{"read":"start['{name}']","type":"int"}}}},{EMPTY_EVENT}"#)
        };
        assert!(codes(&paired("return", &rule("s"))).is_empty());
        assert_eq!(
            codes(&paired("return", &rule("other"))),
            [Code::UnknownStartCapture]
        );
    }

    #[test]
    fn finds_field_references_everywhere_they_can_be() {
        let span_with = |extra: &str| {
            format!(
                r#"{{"target":{{"module":"m","symbol":"f"}},"start":{{"at":{{"event":"enter"}}}},
                "end":{{"events":["return","unwind"]}},
                "emit":{{"span":{{"name":"n","kind":"internal",{extra}}}}}}}"#
            )
        };
        let context =
            r#"{"trace_id":{"field":"gone"},"span_id":"a","trace_flags":1,"remote":true}"#;
        for extra in [
            format!(r#""parent":{{"context":{context}}}"#),
            format!(r#""parent":"root","links":[{{"context":{context}}}]"#),
            r#""parent":"root","links":[{"context":{"trace_id":"a","span_id":"b","trace_flags":1,"remote":true},"attributes":{"a":{"field":"gone"}}}]"#.to_owned(),
            r#""parent":"root","attributes":{"a":{"field":"gone"}}"#.to_owned(),
        ] {
            assert_eq!(codes(&span_with(&extra)), [Code::UnknownField], "{extra}");
        }
        let update = |body: &str| {
            format!(
                r#"{{"target":{{"module":"m","symbol":"f"}},"at":{{"event":"enter"}},
                "emit":{{"span_update":{{"target":"current",{body}}}}}}}"#
            )
        };
        for body in [
            r#""name":{"field":"gone"}"#,
            r#""attributes":{"a":{"field":"gone"}}"#,
            r#""status":{"code":"error","description":{"field":"gone"}}"#,
        ] {
            assert_eq!(codes(&update(body)), [Code::UnknownField], "{body}");
        }
        let metric = |body: &str| {
            format!(
                r#"{{"target":{{"module":"m","symbol":"f"}},"at":{{"event":"enter"}},
                "emit":{{"metrics":[{{"type":"gauge","name":"n","unit":"1",{body}}}]}}}}"#
            )
        };
        for body in [
            r#""value":{"field":"gone"}"#,
            r#""value":1,"attributes":{"a":{"field":"gone"}}"#,
            r#""value":1,"when":{"present":{"field":"gone"}}"#,
        ] {
            assert_eq!(codes(&metric(body)), [Code::UnknownField], "{body}");
        }
        let when = r#"{"target":{"module":"m","symbol":"f"},"at":{"event":"enter"},
            "when":{"and":[{"not":{"is_null":{"field":"gone"}}},{"eq":[1,1]}]},
            "emit":{"event":{"name":"e"}}}"#;
        assert_eq!(codes(when), [Code::UnknownField]);
    }

    #[test]
    fn an_attribute_or_capture_named_like_syntax_isnt_syntax() {
        let attributes = r#"{"target":{"module":"m","symbol":"f"},"at":{"event":"enter"},
            "emit":{"event":{"name":"e","attributes":{"field":"gone","path":"len(x)","read":"x","root":"y"}}}}"#;
        assert!(codes(attributes).is_empty());
    }

    #[test]
    fn finds_capture_cycles_of_any_length_and_allows_chains() {
        let capture = |name: &str, needs: &str| {
            format!(
                r#""{name}":{{"read":{{"if":{{"present":{{"field":"{needs}"}}}},"then":{{"literal":1}},"else":{{"literal":2}}}},"type":"int"}}"#
            )
        };
        let definition_with = |captures: &[String]| {
            format!(
                r#"{{"target":{{"module":"m","symbol":"f"}},"at":{{"event":"enter"}},
                "capture":{{{}}},"emit":{{"event":{{"name":"e"}}}}}}"#,
                captures.join(",")
            )
        };
        assert_eq!(
            codes(&definition_with(&[capture("a", "a")])),
            [Code::CaptureCycle]
        );
        assert_eq!(
            codes(&definition_with(&[capture("a", "b"), capture("b", "a")])),
            [Code::CaptureCycle]
        );
        let leaf = r#""c":{"read":"args['c']","type":"int"}"#.to_owned();
        assert!(codes(&definition_with(&[
            capture("a", "b"),
            capture("b", "c"),
            leaf
        ]))
        .is_empty());
    }

    #[test]
    fn a_cycle_through_a_comparison_counts() {
        let text = r#"{"target":{"module":"m","symbol":"f"},"at":{"event":"enter"},
            "capture":{"a":{"read":{"if":{"or":[{"eq":[{"field":"a"},1]},{"not":{"eq":[1,1]}}]},"then":{"literal":1},"else":{"literal":2}},"type":"int"}},
            "emit":{"event":{"name":"e"}}}"#;
        assert_eq!(codes(text), [Code::CaptureCycle]);
    }

    #[test]
    fn literals_must_match_the_declared_type_exactly() {
        let cases = [
            (r#"{"literal":1}"#, "int", true),
            (r#"{"literal":-0}"#, "int", true),
            (r#"{"literal":1.0}"#, "float", true),
            (r#"{"literal":-0.0}"#, "float", true),
            (r#"{"literal":"a"}"#, "string", true),
            (r#"{"literal":true}"#, "bool", true),
            (r#"{"literal":1.0}"#, "int", false),
            (r#"{"literal":1}"#, "float", false),
            (r#"{"literal":true}"#, "int", false),
            (r#"{"literal":1}"#, "bool", false),
            (r#"{"literal":"1"}"#, "int", false),
            (r#"{"literal":1}"#, "string", false),
        ];
        for (read, kind, fits) in cases {
            let expected = if fits {
                vec![]
            } else {
                vec![Code::LiteralTypeMismatch]
            };
            assert_eq!(
                codes(&point("enter", read, kind)),
                expected,
                "{read} {kind}"
            );
        }
    }

    /// Mixing `int` and `float` is accepted on purpose.
    #[test]
    fn comparisons_check_types() {
        let compare = |condition: &str| {
            format!(
                r#"{{"target":{{"module":"m","symbol":"f"}},"at":{{"event":"enter"}},
                "capture":{{"i":{{"read":"args['i']","type":"int"}},"f":{{"read":"args['f']","type":"float"}},
                "s":{{"read":"args['s']","type":"string"}},"b":{{"read":"args['b']","type":"bool"}}}},
                "when":{condition},"emit":{{"event":{{"name":"e"}}}}}}"#
            )
        };
        for condition in [
            r#"{"ge":[{"field":"i"},100]}"#,
            r#"{"lt":[{"field":"f"},1]}"#,
            r#"{"gt":[{"field":"i"},{"field":"f"}]}"#,
            r#"{"eq":[{"field":"b"},false]}"#,
            r#"{"ne":[{"field":"s"},"x"]}"#,
            r#"{"eq":[1,1.5]}"#,
        ] {
            assert!(codes(&compare(condition)).is_empty(), "{condition}");
        }
        for condition in [
            r#"{"ge":[{"field":"s"},"x"]}"#,
            r#"{"le":[true,false]}"#,
            r#"{"eq":[{"field":"i"},"1"]}"#,
            r#"{"ne":[{"field":"b"},1]}"#,
            r#"{"gt":["x",1]}"#,
        ] {
            assert_eq!(
                codes(&compare(condition)),
                [Code::ConditionTypeMismatch],
                "{condition}"
            );
        }
        // An unknown field is reported as itself, and a string still can't be ordered.
        assert_eq!(
            codes(&compare(r#"{"eq":[{"field":"gone"},1]}"#)),
            [Code::UnknownField]
        );
        assert_eq!(
            codes(&compare(r#"{"gt":[{"field":"gone"},"x"]}"#)),
            [Code::UnknownField, Code::ConditionTypeMismatch]
        );
    }

    #[test]
    fn metric_values_must_be_numbers() {
        let metric = |kind: &str, value: &str| {
            format!(
                r#"{{"target":{{"module":"m","symbol":"f"}},"at":{{"event":"enter"}},
                "capture":{{"i":{{"read":"args['i']","type":"int"}},"f":{{"read":"args['f']","type":"float"}},
                "s":{{"read":"args['s']","type":"string"}},"b":{{"read":"args['b']","type":"bool"}}}},
                "emit":{{"metrics":[{{"type":"{kind}","name":"n","unit":"1","value":{value}}}]}}}}"#
            )
        };
        for (kind, value, expected) in [
            ("counter", "1", None),
            ("counter", "0", None),
            ("counter", "-0.0", None),
            ("histogram", "1.5", None),
            ("up_down_counter", "-1", None),
            ("gauge", "-1.5", None),
            ("counter", r#"{"field":"i"}"#, None),
            ("gauge", r#"{"field":"f"}"#, None),
            ("counter", "-1", Some(Code::NegativeMeasurement)),
            ("histogram", "-0.5", Some(Code::NegativeMeasurement)),
            ("gauge", "\"1\"", Some(Code::MetricRequiresNumber)),
            ("counter", "true", Some(Code::MetricRequiresNumber)),
            (
                "gauge",
                r#"{"field":"s"}"#,
                Some(Code::MetricRequiresNumber),
            ),
            (
                "counter",
                r#"{"field":"b"}"#,
                Some(Code::MetricRequiresNumber),
            ),
        ] {
            let found = codes(&metric(kind, value));
            assert_eq!(
                found,
                expected.into_iter().collect::<Vec<_>>(),
                "{kind} {value}"
            );
        }
    }

    #[test]
    fn requires_must_be_used_by_the_attributes() {
        let event = |attributes: &str, requires: &str| {
            format!(
                r#"{{"target":{{"module":"m","symbol":"f"}},"at":{{"event":"enter"}},
                "capture":{{"x":{{"read":"args['x']","type":"int"}}}},
                "emit":{{"event":{{"name":"e","attributes":{attributes},"requires":{requires}}}}}}}"#
            )
        };
        assert!(codes(&event(r#"{"a":{"field":"x"}}"#, r#"["x"]"#)).is_empty());
        assert_eq!(
            codes(&event(r#"{"a":"x"}"#, r#"["x"]"#)),
            [Code::RequiresNotSelected]
        );
        assert_eq!(codes(&event("{}", r#"["x"]"#)), [Code::RequiresNotSelected]);
    }

    #[test]
    fn observation_updates_need_a_span_this_definition_creates() {
        let point_update = r#"{"target":{"module":"m","symbol":"f"},"at":{"event":"enter"},
            "emit":{"span_update":{"target":"observation","name":"n"}}}"#;
        assert_eq!(codes(point_update), [Code::NoOwnedSpan]);
        let current = point_update.replace("\"observation\"", "\"current\"");
        assert!(codes(&current).is_empty());
        let rule = r#""emit":{"span_update":{"target":"observation","name":"n"}}"#;
        assert!(codes(&paired("return", rule)).is_empty());
        let no_span = paired("return", rule).replace(
            r#""emit":{"span":{"name":"n","kind":"internal","parent":"current"}},"#,
            "",
        );
        assert_eq!(codes(&no_span), [Code::NoOwnedSpan]);
    }

    /// A rename through a capture that can only ever be empty is no name at all.
    #[test]
    fn a_span_rename_cant_be_always_empty_through_a_capture() {
        let rename = |read: &str| {
            paired(
                "return",
                &format!(
                    r#""capture":{{"n":{{"read":{read},"type":"string"}}}},
                    "emit":{{"span_update":{{"target":"observation","name":{{"field":"n"}}}}}}"#
                ),
            )
        };
        let present = r#"{"present":{"path":"args['a']"}}"#;
        for read in [
            r#"{"literal":""}"#.to_owned(),
            format!(r#"{{"if":{present},"then":{{"literal":""}},"else":{{"literal":""}}}}"#),
        ] {
            assert_eq!(
                codes(&rename(&read)),
                [Code::SpanNameRequiresString],
                "{read}"
            );
        }
        for read in [
            format!(r#"{{"if":{present},"then":{{"literal":""}},"else":{{"literal":"ok"}}}}"#),
            format!(r#"{{"if":{present},"then":{{"literal":""}},"else":"args['a']"}}"#),
        ] {
            assert!(codes(&rename(&read)).is_empty(), "{read}");
        }
        let through_start = r#"{"target":{"module":"m","symbol":"f"},
            "start":{"at":{"event":"enter"},"capture":{"n":{"read":{"literal":""},"type":"string"}}},
            "end":{"events":["return","unwind"]},
            "emit":{"span":{"name":"n","kind":"internal","parent":"current"}},
            "on":[{"at":{"event":"return"},"capture":{"m":{"read":"start['n']","type":"string"}},
                   "emit":{"span_update":{"target":"observation","name":{"field":"m"}}}}]}"#;
        assert_eq!(codes(through_start), [Code::SpanNameRequiresString]);
    }

    /// A literal capture is an authored name too (R36). A value read at runtime can't be known here.
    #[test]
    fn a_span_rename_cant_reach_a_reserved_name_through_a_capture() {
        let rename = |read: &str| {
            paired(
                "return",
                &format!(
                    r#""capture":{{"n":{{"read":{read},"type":"string"}}}},
                    "emit":{{"span_update":{{"target":"observation","name":{{"field":"n"}}}}}}"#
                ),
            )
        };
        for read in [
            r#"{"literal":"struct.x"}"#,
            r#"{"literal":"otel.x"}"#,
            r#"{"if":{"present":{"path":"args['a']"}},"then":{"literal":"struct.x"},"else":{"literal":"ok"}}"#,
            r#"{"if":{"present":{"path":"args['a']"}},"then":"args['a']","else":{"if":{"present":{"path":"args['b']"}},"then":"args['b']","else":{"literal":"otel.x"}}}"#,
        ] {
            assert_eq!(codes(&rename(read)), [Code::ReservedName], "{read}");
        }
        for read in [
            r#"{"literal":"ok"}"#,
            r#""args['a']""#,
            r#"{"if":{"present":{"path":"args['a']"}},"then":"args['a']","else":{"literal":"ok"}}"#,
        ] {
            assert!(codes(&rename(read)).is_empty(), "{read}");
        }
        let from_start = r#"{"target":{"module":"m","symbol":"f"},
            "start":{"at":{"event":"enter"},"capture":{"n":{"read":{"literal":"struct.x"},"type":"string"}}},
            "end":{"events":["return","unwind"]},
            "emit":{"span":{"name":"n","kind":"internal","parent":"current"}},
            "on":[{"at":{"event":"return"},
                   "emit":{"span_update":{"target":"observation","name":{"field":"n"}}}}]}"#;
        assert_eq!(codes(from_start), [Code::ReservedName]);
        let through_start = |read: &str| {
            from_start
                .replace(
                    r#""on":[{"at":{"event":"return"},"#,
                    &format!(
                        r#""on":[{{"at":{{"event":"return"}},
                    "capture":{{"m":{{"read":{read},"type":"string"}}}},"#
                    ),
                )
                .replace(r#"{"field":"n"}"#, r#"{"field":"m"}"#)
        };
        for read in [
            r#""start['n']""#,
            r#"{"if":{"present":{"path":"args['a']"}},"then":"start['n']","else":{"literal":"ok"}}"#,
        ] {
            assert_eq!(codes(&through_start(read)), [Code::ReservedName], "{read}");
        }
        // A start capture reading itself is its own problem, and mustn't loop here.
        let own = from_start.replace(r#"{"literal":"struct.x"}"#, r#""start['n']""#);
        assert_eq!(codes(&own), [Code::UnknownStartCapture]);
    }

    #[test]
    fn a_span_rename_must_be_able_to_be_a_name() {
        let rename = |name: &str| {
            format!(
                r#"{{"target":{{"module":"m","symbol":"f"}},"at":{{"event":"enter"}},
                "capture":{{"i":{{"read":"args['i']","type":"int"}},"s":{{"read":"args['s']","type":"string"}}}},
                "emit":{{"span_update":{{"target":"current","name":{name}}}}}}}"#
            )
        };
        for good in [r#""n""#, r#"{"field":"s"}"#] {
            assert!(codes(&rename(good)).is_empty(), "{good}");
        }
        for bad in ["5", "1.5", "true", r#""""#, r#"{"field":"i"}"#] {
            assert_eq!(codes(&rename(bad)), [Code::SpanNameRequiresString], "{bad}");
        }
        // A missing capture is reported as itself.
        assert_eq!(codes(&rename(r#"{"field":"gone"}"#)), [Code::UnknownField]);
    }

    #[test]
    fn a_status_description_needs_code_error_and_a_string() {
        let status = |body: &str| {
            format!(
                r#"{{"target":{{"module":"m","symbol":"f"}},"at":{{"event":"enter"}},
                "capture":{{"i":{{"read":"args['i']","type":"int"}},"s":{{"read":"args['s']","type":"string"}}}},
                "emit":{{"span_update":{{"target":"current","status":{body}}}}}}}"#
            )
        };
        assert!(codes(&status(r#"{"code":"error","description":"x"}"#)).is_empty());
        assert!(codes(&status(r#"{"code":"error","description":{"field":"s"}}"#)).is_empty());
        assert!(codes(&status(r#"{"code":"ok"}"#)).is_empty());
        for body in [
            r#"{"code":"ok","description":"x"}"#,
            r#"{"code":"unset","description":"x"}"#,
            r#"{"code":"error","description":1}"#,
            r#"{"code":"error","description":{"field":"i"}}"#,
        ] {
            assert_eq!(
                codes(&status(body)),
                [Code::InvalidStatusDescription],
                "{body}"
            );
        }
    }

    #[test]
    fn reserves_struct_and_otel_names_everywhere_an_author_writes_one() {
        for name in ["struct.x", "otel.x"] {
            let event = format!(
                r#"{{"target":{{"module":"m","symbol":"f"}},"at":{{"event":"enter"}},"emit":{{"event":{{"name":"{name}"}}}}}}"#
            );
            assert_eq!(codes(&event), [Code::ReservedName], "{event}");
            let attribute = format!(
                r#"{{"target":{{"module":"m","symbol":"f"}},"at":{{"event":"enter"}},"emit":{{"event":{{"name":"e","attributes":{{"{name}":1}}}}}}}}"#
            );
            assert_eq!(codes(&attribute), [Code::ReservedName], "{attribute}");
            let metric = format!(
                r#"{{"target":{{"module":"m","symbol":"f"}},"at":{{"event":"enter"}},"emit":{{"metrics":[{{"type":"gauge","name":"{name}","unit":"1","value":1}}]}}}}"#
            );
            assert_eq!(codes(&metric), [Code::ReservedName], "{metric}");
            let metric_attribute = format!(
                r#"{{"target":{{"module":"m","symbol":"f"}},"at":{{"event":"enter"}},"emit":{{"metrics":[{{"type":"gauge","name":"n","unit":"1","value":1,"attributes":{{"{name}":1}}}}]}}}}"#
            );
            assert_eq!(
                codes(&metric_attribute),
                [Code::ReservedName],
                "{metric_attribute}"
            );
            let update = format!(
                r#"{{"target":{{"module":"m","symbol":"f"}},"at":{{"event":"enter"}},"emit":{{"span_update":{{"target":"current","name":"{name}"}}}}}}"#
            );
            assert_eq!(codes(&update), [Code::ReservedName], "{update}");
            let span = format!(
                r#"{{"target":{{"module":"m","symbol":"f"}},"start":{{"at":{{"event":"enter"}}}},"end":{{"events":["return","unwind"]}},
                "emit":{{"span":{{"name":"{name}","kind":"internal","parent":"root"}}}}}}"#
            );
            assert_eq!(codes(&span), [Code::ReservedName], "{span}");
            let link = format!(
                r#"{{"target":{{"module":"m","symbol":"f"}},"start":{{"at":{{"event":"enter"}}}},"end":{{"events":["return","unwind"]}},
                "emit":{{"span":{{"name":"n","kind":"internal","parent":"root","links":[{{"context":{{"trace_id":"a","span_id":"b","trace_flags":1,"remote":true}},"attributes":{{"{name}":1}}}}]}}}}}}"#
            );
            assert_eq!(codes(&link), [Code::ReservedName], "{link}");
        }
        // Only the two prefixes are reserved.
        for name in ["struct", "otelx.y", "structured.x", "my.struct.x"] {
            let event = format!(
                r#"{{"target":{{"module":"m","symbol":"f"}},"at":{{"event":"enter"}},"emit":{{"event":{{"name":"{name}"}}}}}}"#
            );
            assert!(codes(&event).is_empty(), "{name}");
        }
    }

    #[test]
    fn enforces_the_definition_limit_on_compact_json_to_the_byte() {
        let of_size = |size: usize| {
            let start = r#"{"at":{"event":"enter"},"emit":{"event":{"name":""#;
            let end = r#""}},"target":{"module":"m","symbol":"f"}}"#;
            let name = "n".repeat(size - start.len() - end.len());
            format!("{start}{name}{end}")
        };
        assert!(codes(&of_size(MAX_DEFINITION_BYTES)).is_empty());
        assert_eq!(
            codes(&of_size(MAX_DEFINITION_BYTES + 1)),
            [Code::DefinitionTooLarge]
        );
        // Whitespace doesn't count, and a compact definition measures what it was written as.
        let padded =
            of_size(MAX_DEFINITION_BYTES).replacen('{', &format!("{{{}", " ".repeat(100)), 1);
        assert!(codes(&padded).is_empty());
        let written = of_size(1000);
        assert_eq!(definition(&written).to_json().len(), 1000);
    }

    fn document_codes(observations: &[String]) -> Vec<Code> {
        let mut index = DocumentIndex::default();
        let mut problems = Problems::default();
        for (position, observation) in observations.iter().enumerate() {
            let value = parse(observation.as_bytes()).expect(observation);
            index.check_observation(position, &value, Runtime::Python, &mut problems);
        }
        problems.list.iter().map(|problem| problem.code).collect()
    }

    const SPAN_ON_F: &str = r#"{"definition":{"target":{"module":"m","symbol":"f"},"start":{"at":{"event":"enter"}},
        "end":{"events":["return","unwind"]},"emit":{"span":{"name":"n","kind":"internal","parent":"current"}}}}"#;

    fn observation(id: &str, extra: &str, versions: &[&str]) -> String {
        format!(
            r#"{{"id":"{id}","description":"d",{extra}"versions":[{}]}}"#,
            versions.join(",")
        )
    }

    #[test]
    fn refuses_a_repeated_id_and_allows_distinct_ones() {
        let (a, b) = (observation("a", "", &[]), observation("b", "", &[]));
        assert!(document_codes(&[a.clone(), b]).is_empty());
        assert_eq!(
            document_codes(&[a.clone(), a]),
            [Code::DuplicateObservationId]
        );
    }

    #[test]
    fn span_conflicts_are_across_observations_on_one_target() {
        let (first, second) = (
            observation("a", "", &[SPAN_ON_F]),
            observation("b", "", &[SPAN_ON_F]),
        );
        assert_eq!(
            document_codes(&[first.clone(), second.clone()]),
            [Code::SpanConflict]
        );
        // Versions of one observation don't run together.
        assert!(document_codes(&[observation("a", "", &[SPAN_ON_F, SPAN_ON_F])]).is_empty());
        // A stopped observation doesn't run at all.
        let stopped = observation("b", r#""enabled":false,"#, &[SPAN_ON_F]);
        assert!(document_codes(&[first.clone(), stopped.clone()]).is_empty());
        assert!(document_codes(&[stopped, first.clone()]).is_empty());
        // Another target, or a definition that creates no span, is fine.
        let other = SPAN_ON_F.replace("\"f\"", "\"g\"");
        assert!(document_codes(&[first.clone(), observation("b", "", &[&other])]).is_empty());
        let no_span = r#"{"definition":{"target":{"module":"m","symbol":"f"},"at":{"event":"enter"},"emit":{"event":{"name":"e"}}}}"#;
        assert!(document_codes(&[first.clone(), observation("b", "", &[no_span])]).is_empty());
        // A third creator conflicts with the first.
        let third = observation("c", "", &[SPAN_ON_F]);
        assert_eq!(
            document_codes(&[first, second, third]),
            [Code::SpanConflict, Code::SpanConflict]
        );
    }

    /// Refused on purpose: only the SDK can tell which version would bind, so
    /// a version that may never run still counts.
    #[test]
    fn a_span_conflict_compares_every_version_of_both_observations() {
        let elsewhere = SPAN_ON_F.replace("\"f\"", "\"g\"");
        assert_eq!(
            document_codes(&[
                observation("a", "", &[&elsewhere, SPAN_ON_F]),
                observation("b", "", &[SPAN_ON_F]),
            ]),
            [Code::SpanConflict]
        );
        // A version past the limit is refused, and isn't indexed.
        let past_the_limit = [elsewhere.as_str(); 4]
            .into_iter()
            .chain([SPAN_ON_F])
            .collect::<Vec<_>>();
        assert_eq!(
            document_codes(&[
                observation("a", "", &past_the_limit),
                observation("b", "", &[SPAN_ON_F]),
            ]),
            [Code::CandidateLimit]
        );
    }

    #[test]
    fn a_span_conflict_message_stays_short_whatever_the_names() {
        let long = "a".repeat(30_000);
        let version = SPAN_ON_F.replace("\"f\"", &format!("\"{long}\""));
        let mut index = DocumentIndex::default();
        let mut problems = Problems::default();
        for (position, id) in ["a", "b"].iter().enumerate() {
            let item = observation(id, "", &[&version]);
            index.check_observation(position, &definition(&item), Runtime::Python, &mut problems);
        }
        assert_eq!(problems.list[0].code, Code::SpanConflict);
        assert!(problems.list[0].message.len() < 400);
    }

    #[test]
    fn target_fingerprints_keep_the_parts_apart() {
        assert_ne!(fingerprint(&["ab", "c"]), fingerprint(&["a", "bc"]));
    }

    #[test]
    fn enforces_the_version_limit() {
        let version = r#"{"definition":{"target":{"module":"m","symbol":"f"},"at":{"event":"enter"},"emit":{"event":{"name":"e"}}}}"#;
        assert!(document_codes(&[observation("a", "", &[version; 4])]).is_empty());
        assert_eq!(
            document_codes(&[observation("a", "", &[version; 5])]),
            [Code::CandidateLimit]
        );
    }

    #[test]
    fn enforces_the_description_limit_in_bytes_on_both_levels() {
        let of_bytes = |size: usize| "é".repeat(size / 2) + &"x".repeat(size % 2);
        let observation_with =
            |text: &str| format!(r#"{{"id":"a","description":"{text}","versions":[]}}"#);
        assert!(document_codes(&[observation_with(&of_bytes(1024))]).is_empty());
        assert_eq!(
            document_codes(&[observation_with(&of_bytes(1025))]),
            [Code::DescriptionTooLong]
        );
        let version_with = |text: &str| {
            let version = format!(
                r#"{{"description":"{text}","definition":{{"target":{{"module":"m","symbol":"f"}},"at":{{"event":"enter"}},"emit":{{"event":{{"name":"e"}}}}}}}}"#
            );
            observation("a", "", &[&version])
        };
        assert!(document_codes(&[version_with(&of_bytes(1024))]).is_empty());
        assert_eq!(
            document_codes(&[version_with(&of_bytes(1025))]),
            [Code::DescriptionTooLong]
        );
    }

    #[test]
    fn retirement_timestamps_must_be_real_moments() {
        for good in [
            "2027-01-10T12:00:00Z",
            "2028-02-29T23:59:59Z",
            "2000-02-29T00:00:00Z",
            "2027-12-31T00:00:00.5Z",
            "2027-12-31T00:00:00.123456789Z",
            "0001-01-01T00:00:00Z",
        ] {
            assert!(is_retirement_timestamp(good), "{good}");
        }
        for bad in [
            "2027-02-31T00:00:00Z",
            "2027-02-29T00:00:00Z",
            "1900-02-29T00:00:00Z",
            "2027-04-31T00:00:00Z",
            "2027-13-01T00:00:00Z",
            "2027-00-01T00:00:00Z",
            "2027-01-00T00:00:00Z",
            "2027-01-01T24:00:00Z",
            "2027-01-01T00:60:00Z",
            "2027-01-01T00:00:60Z",
            "0000-01-01T00:00:00Z",
            "2027-01-01Z",
            "20270101T000000Z",
            "2027-01-01 00:00:00Z",
            "2027-01-01T00:00:00",
            "2027-01-01T00:00:00+00:00Z",
            "2027-01-01T00:00:00.Z",
            "2027-01-01T00:00:00.1234567890Z",
            "2027-01-01T00:00:00.xZ",
            "x027-01-01T00:00:00Z",
            "2027-01-01T00:00:0xZ",
            "é027-01-01T00:00:0Z",
            "Z",
        ] {
            assert!(!is_retirement_timestamp(bad), "{bad}");
        }
    }

    #[test]
    fn stops_reporting_at_the_cap() {
        let mut problems = Problems::default();
        for _ in 0..MAX_SEMANTIC_DIAGNOSTICS + 5 {
            problems.report(Code::UnknownField, &Path::Root, String::new);
        }
        assert_eq!(problems.list.len(), MAX_SEMANTIC_DIAGNOSTICS);
    }

    #[test]
    fn points_at_the_problem() {
        let text = paired(
            "return",
            r#""capture":{"a/b":{"read":"len(x)","type":"int"}},"emit":{"event":{"name":"e"}}"#,
        );
        let mut problems = Problems::default();
        let observations = Path::Key(&Path::Root, "observations");
        let item = Path::Index(&observations, 3);
        check_definition(
            &definition(&text),
            Runtime::Python,
            &Path::Key(&item, "definition"),
            &mut problems,
        );
        assert_eq!(
            problems.list[0].path.as_deref(),
            Some("/observations/3/definition/on/0/capture/a~1b/read")
        );
        assert_eq!(problems.list[0].stage().as_str(), "semantic");
        assert!(problems.list[0].position.is_none());
    }

    /// A point definition at `event` with the given body after its `at`.
    fn at(event: &str, body: &str) -> String {
        format!(r#"{{"target":{{"module":"m","symbol":"f"}},"at":{{"event":"{event}"}},{body}}}"#)
    }

    fn metric(name: &str, kind: &str, unit: &str) -> String {
        format!(r#"{{"type":"{kind}","name":"{name}","unit":"{unit}","value":1}}"#)
    }

    #[test]
    fn limits_the_rules_of_a_tracked_operation() {
        let rules = |count: usize| {
            let rule = r#"{"at":{"event":"return"},"emit":{"event":{"name":"e"}}}"#;
            format!(
                r#"{{"target":{{"module":"m","symbol":"f"}},"start":{{"at":{{"event":"enter"}}}},
                "end":{{"events":["return","unwind"]}},"on":[{}]}}"#,
                vec![rule; count].join(",")
            )
        };
        assert!(codes(&rules(MAX_RULES)).is_empty());
        assert_eq!(codes(&rules(MAX_RULES + 1)), [Code::RuleLimit]);
    }

    #[test]
    fn limits_the_outputs_of_one_trigger() {
        let outputs = |metrics: usize| {
            let metrics: Vec<_> = (0..metrics)
                .map(|index| metric(&format!("m{index}"), "counter", "1"))
                .collect();
            at(
                "enter",
                &format!(
                    r#""emit":{{"event":{{"name":"e"}},"metrics":[{}]}}"#,
                    metrics.join(",")
                ),
            )
        };
        assert!(codes(&outputs(MAX_OUTPUTS - 1)).is_empty());
        let mut problems = Problems::default();
        check_definition(
            &definition(&outputs(MAX_OUTPUTS)),
            Runtime::Python,
            &Path::Root,
            &mut problems,
        );
        assert_eq!(problems.list.len(), 1);
        assert_eq!(problems.list[0].code, Code::OutputLimit);
        assert_eq!(problems.list[0].path.as_deref(), Some("/emit"));
        // The limit is per trigger, not per definition.
        let rule = |index: usize| {
            format!(
                r#"{{"at":{{"event":"return"}},"emit":{{"metrics":[{}]}}}}"#,
                vec![metric(&format!("r{index}"), "counter", "1"); MAX_OUTPUTS].join(",")
            )
        };
        let spread = format!(
            r#"{{"target":{{"module":"m","symbol":"f"}},"start":{{"at":{{"event":"enter"}}}},
            "end":{{"events":["return","unwind"]}},"on":[{},{}]}}"#,
            rule(0),
            rule(1)
        );
        assert!(codes(&spread).is_empty());
    }

    #[test]
    fn limits_the_links_of_a_span_and_a_span_update() {
        let links =
            |count: usize| vec![r#"{"context":{"trace_id":"t","span_id":"s"}}"#; count].join(",");
        let span = |count: usize| {
            format!(
                r#"{{"target":{{"module":"m","symbol":"f"}},"start":{{"at":{{"event":"enter"}}}},
                "end":{{"events":["return","unwind"]}},
                "emit":{{"span":{{"name":"n","kind":"internal","parent":"current","links":[{}]}}}}}}"#,
                links(count)
            )
        };
        assert!(codes(&span(MAX_LINKS)).is_empty());
        assert_eq!(codes(&span(MAX_LINKS + 1)), [Code::LinkLimit]);
        let update = |count: usize| {
            at(
                "enter",
                &format!(
                    r#""emit":{{"span_update":{{"target":"current","links":[{}]}}}}"#,
                    links(count)
                ),
            )
        };
        assert!(codes(&update(MAX_LINKS)).is_empty());
        assert_eq!(codes(&update(MAX_LINKS + 1)), [Code::LinkLimit]);
    }

    /// `depth` levels of condition: nots around one presence test.
    fn nots(depth: usize) -> String {
        format!(
            r#"{}{{"present":{{"path":"args['a']"}}}}{}"#,
            r#"{"not":"#.repeat(depth - 1),
            "}".repeat(depth - 1)
        )
    }

    #[test]
    fn limits_how_deep_conditions_and_choices_nest() {
        let when = |depth: usize| {
            at(
                "enter",
                &format!(
                    r#""when":{},"emit":{{"event":{{"name":"e"}}}}"#,
                    nots(depth)
                ),
            )
        };
        assert!(codes(&when(MAX_EXPRESSION_DEPTH)).is_empty());
        assert_eq!(
            codes(&when(MAX_EXPRESSION_DEPTH + 1)),
            [Code::ExpressionDepthLimit]
        );
        // A choice is one level more than its deepest part, and choices can nest in branches.
        let choice = |depth: usize| {
            let mut read = r#""args['a']""#.to_owned();
            for _ in 0..depth {
                read = format!(
                    r#"{{"if":{{"present":{{"path":"args['a']"}}}},"then":{read},"else":{{"literal":0}}}}"#
                );
            }
            read
        };
        assert!(codes(&point("enter", &choice(MAX_EXPRESSION_DEPTH - 1), "int")).is_empty());
        assert_eq!(
            codes(&point("enter", &choice(MAX_EXPRESSION_DEPTH), "int")),
            [Code::ExpressionDepthLimit]
        );
        // A metric's own condition counts too.
        let metric_when = |depth: usize| {
            at(
                "enter",
                &format!(
                    r#""emit":{{"metrics":[{{"type":"counter","name":"m","unit":"1","value":1,"when":{}}}]}}"#,
                    nots(depth)
                ),
            )
        };
        assert!(codes(&metric_when(MAX_EXPRESSION_DEPTH)).is_empty());
        assert_eq!(
            codes(&metric_when(MAX_EXPRESSION_DEPTH + 1)),
            [Code::ExpressionDepthLimit]
        );
    }

    /// One `and` of `count` comparisons, which takes `count + 1` operations.
    fn and_of(count: usize) -> String {
        let comparison = r#"{"eq":[1,1]}"#;
        format!(r#"{{"and":[{}]}}"#, vec![comparison; count].join(","))
    }

    #[test]
    fn counts_condition_operations_on_the_costliest_path_at_each_point() {
        let when = |count: usize| {
            at(
                "enter",
                &format!(
                    r#""when":{},"emit":{{"event":{{"name":"e"}}}}"#,
                    and_of(count)
                ),
            )
        };
        assert!(codes(&when(MAX_CONDITION_OPERATIONS - 1)).is_empty());
        assert_eq!(
            codes(&when(MAX_CONDITION_OPERATIONS)),
            [Code::ConditionOperationLimit]
        );
        // A choice costs its condition, one to choose, and its costlier branch only.
        let half = MAX_CONDITION_OPERATIONS / 2;
        let choice = format!(
            r#"{{"if":{},"then":{{"if":{},"then":"args['a']","else":"args['b']"}},"else":{{"literal":0}}}}"#,
            and_of(half - 1),
            and_of(half - 3)
        );
        // half for the outer condition, one to choose, then half - 2 and one more for the inner choice.
        assert!(codes(&point("enter", &choice, "int")).is_empty());
        let over = choice.replacen(&and_of(half - 1), &and_of(half), 1);
        assert_eq!(
            codes(&point("enter", &over, "int")),
            [Code::ConditionOperationLimit]
        );
        // Rules at one point add up; rules at different points don't.
        let rules = |second: &str| {
            format!(
                r#"{{"target":{{"module":"m","symbol":"f"}},"start":{{"at":{{"event":"enter"}}}},
                "end":{{"events":["return","unwind"]}},"on":[
                {{"at":{{"event":"return"}},"when":{},"emit":{{"event":{{"name":"e"}}}}}},
                {{"at":{{"event":"{second}"}},"when":{},"emit":{{"event":{{"name":"e"}}}}}}]}}"#,
                and_of(half),
                and_of(half)
            )
        };
        assert!(codes(&rules("unwind")).is_empty());
        let mut problems = Problems::default();
        check_definition(
            &definition(&rules("return")),
            Runtime::Python,
            &Path::Root,
            &mut problems,
        );
        assert_eq!(problems.list.len(), 1);
        assert_eq!(problems.list[0].code, Code::ConditionOperationLimit);
        assert_eq!(problems.list[0].path.as_deref(), Some("/on/1"));
    }

    #[test]
    fn counts_distinct_reads_of_the_running_code_per_point() {
        let reads = |reads: &[&str]| {
            let captures: Vec<_> = reads
                .iter()
                .enumerate()
                .map(|(index, read)| format!(r#""c{index}":{{"read":"{read}","type":"int"}}"#))
                .collect();
            at(
                "return",
                &format!(
                    r#""capture":{{{}}},"emit":{{"event":{{"name":"e"}}}}"#,
                    captures.join(",")
                ),
            )
        };
        let names: Vec<String> = (0..=MAX_READ_INPUTS)
            .map(|index| format!("args['a{index}']"))
            .collect();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        assert!(codes(&reads(&names[..MAX_READ_INPUTS])).is_empty());
        assert_eq!(codes(&reads(&names)), [Code::ReadInputLimit]);
        // The same read twice at one point is one input, however it's spelled.
        let mut repeated = names[..MAX_READ_INPUTS].to_vec();
        repeated.push("args[\\\"a0\\\"]");
        assert!(codes(&reads(&repeated)).is_empty());
        // The result is read from the code like anything else.
        let mut result = names[..MAX_READ_INPUTS].to_vec();
        result.push("result");
        assert_eq!(codes(&reads(&result)), [Code::ReadInputLimit]);

        // A read at the start and again in a rule counts twice; start captures don't count at all.
        let paired = |start_reads: usize, rule_reads: &[&str]| {
            let start: Vec<_> = (0..start_reads)
                .map(|index| format!(r#""s{index}":{{"read":"args['a{index}']","type":"int"}}"#))
                .collect();
            let rule: Vec<_> = rule_reads
                .iter()
                .enumerate()
                .map(|(index, read)| format!(r#""r{index}":{{"read":"{read}","type":"int"}}"#))
                .collect();
            format!(
                r#"{{"target":{{"module":"m","symbol":"f"}},
                "start":{{"at":{{"event":"enter"}},"capture":{{{}}}}},
                "end":{{"events":["return","unwind"]}},
                "on":[{{"at":{{"event":"return"}},"capture":{{{}}},"emit":{{"event":{{"name":"e"}}}}}}]}}"#,
                start.join(","),
                rule.join(",")
            )
        };
        assert!(codes(&paired(4, &names[..4])).is_empty());
        assert_eq!(codes(&paired(4, &names[..5])), [Code::ReadInputLimit]);
        let from_start = [
            "start['s0']",
            "start['s1']",
            "start['s2']",
            "start['s3']",
            "start['s0']",
        ];
        assert!(codes(&paired(4, &from_start)).is_empty());
        // Nor do durations, which the runtime measures itself.
        let with_duration = paired(4, &names[..4]).replace(
            r#""r0":{"read":"args['a0']","type":"int"}"#,
            r#""r0":{"read":"args['a0']","type":"int"},"d":{"read":"duration_s","type":"float"}"#,
        );
        assert!(with_duration.contains("duration_s"));
        assert!(codes(&with_duration).is_empty());

        // A presence test reads the code too, including inside a choice's condition.
        let present = format!(
            r#"{{"target":{{"module":"m","symbol":"f"}},"at":{{"event":"enter"}},
            "capture":{{{}}},"when":{{"present":{{"path":"args['z']"}}}},"emit":{{"event":{{"name":"e"}}}}}}"#,
            (0..MAX_READ_INPUTS)
                .map(|index| format!(r#""c{index}":{{"read":"args['a{index}']","type":"int"}}"#))
                .collect::<Vec<_>>()
                .join(",")
        );
        assert_eq!(codes(&present), [Code::ReadInputLimit]);
    }

    /// In an operation tracked from `before` an await, a rule at plain `after` and one at that
    /// await's `after` run at one point, so their condition work adds up.
    #[test]
    fn a_plain_after_is_the_tracked_awaits_after() {
        let operation =
            r#"{"kind":"await_assignment","call":"self.store.count","assign_to":"total"}"#;
        let rules = |second: &str| {
            format!(
                r#"{{"target":{{"module":"m","symbol":"f"}},
                "start":{{"at":{{"event":"before","operation":{operation}}}}},
                "end":{{"events":["after","unwind"]}},"on":[
                {{"at":{{"event":"after"}},"when":{},"emit":{{"event":{{"name":"e"}}}}}},
                {{"at":{second},"when":{},"emit":{{"event":{{"name":"e"}}}}}}]}}"#,
                and_of(MAX_CONDITION_OPERATIONS / 2),
                and_of(MAX_CONDITION_OPERATIONS / 2)
            )
        };
        let named = format!(r#"{{"event":"after","operation":{operation}}}"#);
        assert_eq!(codes(&rules(&named)), [Code::ConditionOperationLimit]);
        assert_eq!(
            codes(&rules(r#"{"event":"after"}"#)),
            [Code::ConditionOperationLimit]
        );
        let other = named.replace("self.store.count", "self.store.other");
        assert!(codes(&rules(&other)).is_empty());
    }

    #[test]
    fn doesnt_count_the_work_of_a_definition_thats_already_wrong() {
        let text = at(
            "enter",
            &format!(
                r#""when":{},"emit":{{"event":{{"name":"struct.x"}}}}"#,
                nots(MAX_EXPRESSION_DEPTH + 1)
            ),
        );
        assert_eq!(codes(&text), [Code::ReservedName]);
    }

    fn metric_version(metrics: &[String]) -> String {
        format!(
            r#"{{"definition":{}}}"#,
            at(
                "return",
                &format!(r#""emit":{{"metrics":[{}]}}"#, metrics.join(","))
            )
        )
    }

    #[test]
    fn metrics_with_one_name_must_agree_on_instrument_and_unit() {
        let ms = metric_version(&[metric("q.duration", "histogram", "ms")]);
        let s = metric_version(&[metric("q.duration", "histogram", "s")]);
        let counter = metric_version(&[metric("q.duration", "counter", "ms")]);
        let float = metric_version(&[
            r#"{"type":"histogram","name":"q.duration","unit":"ms","value":1.5}"#.to_owned(),
        ]);
        // The same instrument can be fed from anywhere, with integer or float values.
        assert!(document_codes(&[
            observation("a", "", &[&ms]),
            observation("b", "", &[&ms, &float]),
        ])
        .is_empty());
        // Across observations.
        assert_eq!(
            document_codes(&[observation("a", "", &[&ms]), observation("b", "", &[&s])]),
            [Code::MetricConflict]
        );
        assert_eq!(
            document_codes(&[
                observation("a", "", &[&ms]),
                observation("b", "", &[&counter])
            ]),
            [Code::MetricConflict]
        );
        // Across versions of one observation: processes running different versions share the
        // instrument.
        assert_eq!(
            document_codes(&[observation("a", "", &[&ms, &s])]),
            [Code::MetricConflict]
        );
        // Within one definition, and in a rule.
        let both = metric_version(&[
            metric("q.duration", "histogram", "ms"),
            metric("q.duration", "gauge", "ms"),
        ]);
        assert_eq!(
            document_codes(&[observation("a", "", &[&both])]),
            [Code::MetricConflict]
        );
        let in_a_rule = format!(
            r#"{{"definition":{{"target":{{"module":"m","symbol":"g"}},"start":{{"at":{{"event":"enter"}}}},
            "end":{{"events":["return","unwind"]}},
            "on":[{{"at":{{"event":"return"}},"emit":{{"metrics":[{}]}}}}]}}}}"#,
            metric("q.duration", "histogram", "s")
        );
        assert_eq!(
            document_codes(&[
                observation("a", "", &[&ms]),
                observation("b", "", &[&in_a_rule])
            ]),
            [Code::MetricConflict]
        );
        // A stopped observation records nothing.
        assert!(document_codes(&[
            observation("a", "", &[&ms]),
            observation("b", r#""enabled":false,"#, &[&s]),
        ])
        .is_empty());
    }

    #[test]
    fn a_metric_conflict_points_at_what_differs() {
        let mut index = DocumentIndex::default();
        let mut problems = Problems::default();
        let versions = [
            metric_version(&[metric("q.n", "counter", "1")]),
            metric_version(&[metric("q.n", "counter", "{item}")]),
            metric_version(&[metric("q.n", "gauge", "{item}")]),
        ];
        for (position, version) in versions.iter().enumerate() {
            let item = observation(&format!("o{position}"), "", &[version]);
            index.check_observation(position, &definition(&item), Runtime::Python, &mut problems);
        }
        let found: Vec<_> = problems
            .list
            .iter()
            .map(|problem| (problem.code, problem.path.as_deref().unwrap_or("")))
            .collect();
        assert_eq!(
            found,
            [
                (
                    Code::MetricConflict,
                    "/observations/1/versions/0/definition/emit/metrics/0/unit"
                ),
                (
                    Code::MetricConflict,
                    "/observations/2/versions/0/definition/emit/metrics/0/type"
                ),
            ]
        );
        assert!(problems.list[0].message.contains("observation 0"));
    }

    #[test]
    fn bounds_the_metric_name_index() {
        let per_version = MAX_OUTPUTS;
        let mut index = DocumentIndex::default();
        let mut problems = Problems::default();
        let mut position = 0;
        let mut names = 0;
        while names <= MAX_METRIC_NAMES {
            let metrics: Vec<_> = (0..per_version)
                .map(|offset| metric(&format!("m{}", names + offset), "counter", "1"))
                .collect();
            names += per_version;
            let item = observation(&format!("o{position}"), "", &[&metric_version(&metrics)]);
            index.check_observation(position, &definition(&item), Runtime::Python, &mut problems);
            position += 1;
        }
        assert_eq!(index.metrics.len(), MAX_METRIC_NAMES);
        let found: Vec<_> = problems.list.iter().map(|problem| problem.code).collect();
        assert_eq!(found, [Code::TooManyMetricNames]);
    }

    fn warnings(text: &str) -> Vec<(Code, String)> {
        standard_name_warnings(&definition(text))
            .into_iter()
            .map(|warning| (warning.code, warning.path.unwrap_or_default()))
            .collect()
    }

    #[test]
    fn warns_on_names_in_an_opentelemetry_namespace() {
        let text = format!(
            r#"{{"target":{{"module":"m","symbol":"f"}},"start":{{"at":{{"event":"enter"}}}},
            "end":{{"events":["return","unwind"]}},
            "emit":{{"span":{{"name":"http.request","kind":"server","parent":"current",
                "attributes":{{"http.route":"/a","query.limit":1,"https.x":1}},
                "links":[{{"context":{{"trace_id":"t","span_id":"s"}},"attributes":{{"messaging.system":"q"}}}}]}}}},
            "on":[{{"at":{{"event":"unwind"}},"emit":{{
                "event":{{"name":"exception","attributes":{{"exception.type":"x","error":"x"}}}},
                "span_update":{{"target":"observation","name":"db.query","attributes":{{"error.type":"x"}}}},
                "metrics":[{}]}}}}]}}"#,
            metric("db.client.operation.duration", "histogram", "s")
        );
        let found = warnings(&text);
        let expected = [
            "/emit/span/name",
            "/emit/span/attributes/http.route",
            "/emit/span/links/0/attributes/messaging.system",
            "/on/0/emit/event/attributes/exception.type",
            "/on/0/emit/span_update/name",
            "/on/0/emit/span_update/attributes/error.type",
            "/on/0/emit/metrics/0/name",
        ];
        assert_eq!(
            found,
            expected
                .iter()
                .map(|path| (Code::StandardName, (*path).to_owned()))
                .collect::<Vec<_>>()
        );
        // A warning refuses nothing.
        assert!(codes(&text).is_empty());
        assert_eq!(Code::StandardName.severity(), crate::Severity::Warning);
        assert_eq!(Code::SpanConflict.severity(), crate::Severity::Error);
    }

    #[test]
    fn the_namespace_list_is_clean() {
        let lines: Vec<&str> = STANDARD_NAMESPACES
            .lines()
            .filter(|line| !line.starts_with('#'))
            .collect();
        assert!(lines.len() > 50, "{}", lines.len());
        let mut sorted = lines.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(lines, sorted);
        for line in &lines {
            assert!(
                !line.is_empty()
                    && line.bytes().all(|byte| byte.is_ascii_lowercase()
                        || byte.is_ascii_digit()
                        || byte == b'_'),
                "{line:?}"
            );
            assert!(
                !["otel", "struct"].contains(line),
                "{line}: refused, not warned on"
            );
        }
        assert_eq!(standard_namespace("http.route"), Some("http"));
        assert_eq!(standard_namespace("http"), None);
        assert_eq!(standard_namespace("query.http.route"), None);
    }
    fn node_problems(text: &str) -> Vec<(Code, String)> {
        let mut problems = Problems::default();
        check_definition(&definition(text), Runtime::Node, &Path::Root, &mut problems);
        problems
            .list
            .into_iter()
            .map(|problem| (problem.code, problem.path.unwrap_or_default()))
            .collect()
    }

    const NODE_TARGET: &str =
        r#""target":{"module":"@acme/agent/src/worker.ts","symbol":"Worker.prototype.run"}"#;

    #[test]
    fn node_captures_function_boundaries_with_args_this_result_and_exception() {
        for text in [
            format!(
                r#"{{{NODE_TARGET},"at":{{"event":"enter"}},"capture":{{"id":{{"read":"args['this'].id","type":"string"}}}},{EMPTY_EVENT}}}"#
            ),
            format!(
                r#"{{{NODE_TARGET},"at":{{"event":"return"}},"capture":{{"n":{{"read":"result['n']","type":"int"}}}},{EMPTY_EVENT}}}"#
            ),
            format!(
                r#"{{{NODE_TARGET},"at":{{"event":"unwind"}},"capture":{{"t":{{"read":"exception.type","type":"string"}}}},{EMPTY_EVENT}}}"#
            ),
            format!(
                r#"{{{NODE_TARGET},"start":{{"at":{{"event":"enter"}},"capture":{{"s":{{"read":"args['s']","type":"int"}}}}}},
                "end":{{"events":["return","unwind"]}},
                "emit":{{"span":{{"name":"n","kind":"internal","parent":"current"}}}},
                "on":[{{"at":{{"event":"return"}},"capture":{{"d":{{"read":"duration_s","type":"float"}}}},{EMPTY_EVENT}}},
                      {{"at":{{"event":"unwind"}},{EMPTY_EVENT}}}]}}"#
            ),
        ] {
            assert_eq!(node_problems(&text), Vec::new(), "{text}");
        }
    }

    #[test]
    fn node_refuses_interior_points_and_locals() {
        let refused = |text: String, paths: &[&str]| {
            let found = node_problems(&text);
            let expected: Vec<_> = paths
                .iter()
                .map(|path| (Code::UnsupportedOnRuntime, (*path).to_owned()))
                .collect();
            assert_eq!(found, expected, "{text}");
            // Python can do all of it.
            let python = text.replace("@acme/agent/src/worker.ts", "acme.worker");
            assert_eq!(codes(&python), Vec::new(), "{python}");
        };
        refused(
            format!(
                r#"{{{NODE_TARGET},"at":{{"event":"except","handler":{{"source":"ValueError"}}}},{EMPTY_EVENT}}}"#
            ),
            &["/at"],
        );
        refused(
            format!(
                r#"{{{NODE_TARGET},"at":{{"event":"location","location":{{"line":3,"column":0,"source_digest":"sha256:{}"}}}},{EMPTY_EVENT}}}"#,
                "0".repeat(64)
            ),
            &["/at"],
        );
        refused(
            format!(
                r#"{{{NODE_TARGET},"start":{{"at":{{"event":"before","operation":{{"kind":"await_assignment","call":"client.send","assign_to":"reply"}}}}}},
                "end":{{"events":["after","unwind"]}},
                "emit":{{"span":{{"name":"n","kind":"client","parent":"current"}}}},
                "on":[{{"at":{{"event":"after"}},{EMPTY_EVENT}}}]}}"#
            ),
            &["/start/at", "/on/0/at", "/end/events"],
        );
        refused(
            format!(
                r#"{{{NODE_TARGET},"start":{{"at":{{"event":"enter"}}}},"end":{{"events":["return","unwind"]}},
                "on":[{{"at":{{"event":"except","handler":{{"source":"E"}}}},{EMPTY_EVENT}}},{{"at":{{"event":"return"}},{EMPTY_EVENT}}}]}}"#
            ),
            &["/on/0/at"],
        );
        refused(
            format!(
                r#"{{{NODE_TARGET},"at":{{"event":"return"}},"capture":{{"x":{{"read":"locals['total']","type":"int"}}}},
                "when":{{"present":{{"path":"locals['seen']"}}}},{EMPTY_EVENT}}}"#
            ),
            &["/capture/x/read", "/when/present/path"],
        );
    }

    #[test]
    fn each_runtime_refuses_the_others_module_names() {
        let at = |module: &str| {
            format!(
                r#"{{"target":{{"module":"{module}","symbol":"run"}},"at":{{"event":"enter"}},{EMPTY_EVENT}}}"#
            )
        };
        assert_eq!(
            node_problems(&at("acme.jobs")),
            [(Code::UnsupportedOnRuntime, "/target/module".to_owned())]
        );
        assert_eq!(node_problems(&at("@acme/jobs/src/run.ts")), Vec::new());
        assert_eq!(
            codes(&at("@acme/jobs/src/run.ts")),
            [Code::UnsupportedOnRuntime]
        );
        assert_eq!(codes(&at("acme.jobs")), Vec::new());
        // Static and instance methods of one name are different symbols.
        for symbol in [
            "run",
            "Worker.run",
            "Worker.prototype.run",
            "createAgent.validate",
            "agent.tools.search.execute",
        ] {
            let text = at("@acme/jobs/src/run.ts").replace("\"run\"", &format!("\"{symbol}\""));
            assert_eq!(node_problems(&text), Vec::new(), "{symbol}");
        }
    }
}
